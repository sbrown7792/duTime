/* duTime front end.
 *
 * No build step and no framework: a vendored ECharts plus this file. The
 * service has to keep building on an unattended Ubuntu box years from now,
 * and an npm toolchain is a permanent tax for no benefit at this size.
 *
 * Colour is taken from CSS custom properties rather than hardcoded, so the
 * validated palette lives in exactly one place and theme switching is a single
 * re-read.
 */
'use strict';

const $ = (s) => document.querySelector(s);
const $$ = (s) => Array.from(document.querySelectorAll(s));

const state = {
  root: null,
  metric: 'apparent',
  window: '-24h',
  path: null,
  scans: [],
  scanIdx: 0,
  mode: 'exclusive',
  listSort: 'size',
  listDesc: true,
  /// 'relative' scales each trend to its own range; 'absolute' puts them all
  /// on one scale from zero. Remembered per browser, since which question you
  /// are asking tends to be a habit rather than a per-visit decision.
  sparkScale: localStorage.getItem('dutime.sparkScale') || 'relative',
  /// 'fit' scales the used-space chart to the range in the window; 'fs' runs
  /// it from zero to the size of the filesystem. Two different questions —
  /// "what did this week do" and "how much room is left" — and which one you
  /// are asking is a habit, so it is remembered per browser.
  usedScale: localStorage.getItem('dutime.usedScale') || 'fit',
  dir: 'gainers',
  collapse: true,
  view: 'overview',
  lastChanges: [],
};

const charts = {};

// ── busy state ─────────────────────────────────────────────────────────

/* A root change on a large tree takes a second or more — the snapshot has to
 * be built before anything can be drawn — and until it lands the screen still
 * shows the *previous* root. That is worse than showing nothing: it is not
 * stale, it is another directory's numbers under the new root's name.
 *
 * So two signals. A progress bar says work is happening, and the content is
 * dimmed and made inert to say that what you are looking at is not the answer
 * yet. Both are bracketed around whole operations rather than individual
 * requests: the Explorer fires four in sequence, and a per-request indicator
 * would blink off between each one.
 */
let busyDepth = 0;
let busyTimer = null;

/* Per-pane progress.
 *
 * The page-level bar is right for a root change, when every pane is about to
 * be replaced. It is wrong for descending into a directory: the panes finish
 * at different times — the listing in milliseconds, the treemap after the
 * layout — and a single bar that clears when the last one lands says nothing
 * about which is still working.
 *
 * So each pane carries its own. The bar sits on the card's own top edge and
 * the card's body dims, which also answers "did my click register?" for the
 * one thing you clicked on.
 */
async function inPane(sel, fn) {
  const el = $(sel);
  // Shorter hold-off than the page-level bar: a pane is a smaller, more
  // local change, and 120ms is about the point where a click stops feeling
  // like it did nothing.
  const timer = el ? setTimeout(() => el.classList.add('busy'), 120) : null;
  try {
    return await fn();
  } finally {
    clearTimeout(timer);
    if (el) el.classList.remove('busy');
  }
}

/** Blank every pane that is about to be answered for a different root. */
function clearPanes(msg) {
  const note = `<div class="empty">${escapeHtml(msg)}</div>`;
  for (const sel of ['#listing', '#seriesTable', '#gainTable', '#changesTable']) {
    const el = $(sel);
    if (el) el.innerHTML = note;
  }
  for (const c of Object.values(charts)) c.clear();
  $('#crumbs').innerHTML = '';
  $('#listSub').textContent = '';
}

/** Wrap an operation so the UI reflects that it is running. */
async function busy(fn) {
  // Held back briefly: a warm switch finishes in ~20ms, and a spinner that
  // appears and vanishes inside a single frame reads as a glitch, not as
  // progress. If the work beats the timer, nothing is ever shown.
  if (++busyDepth === 1) {
    busyTimer = setTimeout(() => {
      document.body.classList.add('loading');
      $('#main').setAttribute('aria-busy', 'true');
    }, 150);
  }
  try {
    return await fn();
  } finally {
    if (--busyDepth <= 0) {
      busyDepth = 0;
      clearTimeout(busyTimer);
      document.body.classList.remove('loading');
      $('#main').removeAttribute('aria-busy');
    }
  }
}

/* Which load is current.
 *
 * Switching root twice in quick succession leaves two sets of requests in
 * flight, and nothing guarantees they come back in order — the first root's
 * slower reply can land last and paint itself over the root you actually
 * chose, with the picker still naming the other one. Every loader takes a
 * ticket on entry and drops its result if the ticket is no longer current.
 */
let loadGen = 0;
const newLoad = () => ++loadGen;
const isCurrent = (gen) => gen === loadGen;

// ── helpers ────────────────────────────────────────────────────────────

function cssVar(name) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

/** Binary sizes, matching what the CLI prints. */
function fmtSize(n) {
  const neg = n < 0;
  let v = Math.abs(n);
  const u = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
  let i = 0;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  const s = i === 0 ? `${v} B` : `${v.toFixed(1)} ${u[i]}`;
  return neg ? `−${s}` : s;
}

/** Signed size with an explicit glyph, so growth never reads by colour alone. */
function fmtDelta(n) {
  if (n === 0) return '0';
  return (n > 0 ? '+' : '−') + fmtSize(Math.abs(n));
}

/** Item counts, compactly.
 *
 * A directory with 895,930 files under it does not need nine characters
 * spent on the last three digits — nobody reads a file count to the unit,
 * and at these magnitudes the exact figure changes between one scan and the
 * next anyway. Below 10,000 the exact number is short enough to keep, so it
 * is kept. The precise value always survives in the row's tooltip.
 */
function fmtCount(n) {
  if (n < 10_000) return n.toLocaleString();
  if (n < 1_000_000) return `${Math.round(n / 1000).toLocaleString()}k`;
  if (n < 1_000_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  return `${(n / 1_000_000_000).toFixed(1)}B`;
}

function fmtTime(epoch) {
  const d = new Date(epoch * 1000);
  return d.toLocaleString(undefined, {
    year: 'numeric', month: 'short', day: '2-digit',
    hour: '2-digit', minute: '2-digit',
  });
}

function fmtDate(epoch) {
  return new Date(epoch * 1000).toLocaleDateString(undefined, { month: 'short', day: 'numeric' });
}

function toast(msg) {
  const t = $('#toast');
  t.textContent = msg;
  t.classList.add('on');
  clearTimeout(toast._t);
  toast._t = setTimeout(() => t.classList.remove('on'), 5000);
}

/* What to do about an unreadable path, which depends on where it lives.
 *
 * On a local filesystem the kernel checks permissions, so CAP_DAC_READ_SEARCH
 * bypasses them. On NFS or SMB the *server* checks, against the numeric uid
 * duTime presents, and cannot see a client capability — so the usual advice
 * is not merely unhelpful there, it sends you to verify something that was
 * never going to work.
 */
function permissionAdvice(o) {
  if (o.server_authorized) {
    return `This root is on <b>${escapeHtml(o.fstype)}</b>, where the server enforces `
      + 'permissions against the uid duTime presents. A capability on this machine '
      + 'changes nothing, and root_squash means running as root reads less, not more. '
      + 'Make the uid match: run duTime as the user that owns the files, or grant that '
      + 'uid access on the server.';
  }
  if (o.fstype) {
    return `This root is on <b>${escapeHtml(o.fstype)}</b>, a local filesystem, so `
      + 'CAP_DAC_READ_SEARCH does grant read and traverse on everything. The system unit '
      + 'sets it; the --user unit deliberately has none.';
  }
  return 'Run duTime with CAP_DAC_READ_SEARCH (the system unit does) to read directories '
    + 'it does not own — unless this root is on a network share, where the server checks '
    + 'the uid instead and capabilities do not apply.';
}

// ── sign-in ────────────────────────────────────────────────────────────

/* The token lives in localStorage and rides on an Authorization header.
 *
 * Not a cookie: a cookie is attached by the browser to any request to this
 * origin, including one triggered by a form on someone else's page, which is
 * what CSRF is. A header has to be set deliberately by our own code, so that
 * whole class of problem does not arise and there is no need for tokens,
 * double-submit or SameSite reasoning.
 *
 * localStorage rather than sessionStorage so a reload does not sign you out,
 * which for a dashboard left open on a second monitor is the difference
 * between useful and irritating.
 */
const TOKEN_KEY = 'dutime.token';
const getToken = () => localStorage.getItem(TOKEN_KEY) || '';
const setToken = (t) => t ? localStorage.setItem(TOKEN_KEY, t) : localStorage.removeItem(TOKEN_KEY);

async function api(path, params = {}) {
  const q = new URLSearchParams();
  if (state.root != null) q.set('root', state.root);
  q.set('metric', state.metric);
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== null) q.set(k, v);
  }
  const headers = {};
  const t = getToken();
  if (t) headers.Authorization = `Bearer ${t}`;
  const r = await fetch(`/api/v1/${path}?${q}`, { headers });
  const j = await r.json().catch(() => ({ error: `${r.status} ${r.statusText}` }));
  if (r.status === 401) {
    const e = new Error(j.error || 'sign in to view this');
    e.needsAuth = true;
    throw e;
  }
  if (!r.ok) throw new Error(j.error || `request failed: ${r.status}`);
  return j;
}

/* The status line: which build is answering, and how much disk it is using.
 *
 * Which build matters because duTime is deployed by copying a binary to a
 * server, and a version number alone cannot tell you whether the copy landed
 * — it is identical across every build between releases. The commit and the
 * binary's own mtime can.
 *
 * Its own size matters because a tool that reports on disk usage should be
 * willing to say what it is costing.
 */
async function loadStatus() {
  let h;
  try {
    h = await api('health');
  } catch {
    $('#status').textContent = '';
    return;
  }
  const db = (h.db_bytes || 0) + (h.wal_bytes || 0);
  // rel="noreferrer" is not boilerplate here: this page is usually served
  // from an internal host, and without it the referrer hands that hostname
  // to github.com on every click. It implies noopener too.
  const repo = h.repository
    ? `<a href="${escapeHtml(h.repository)}" target="_blank" rel="noreferrer">source</a>`
    : null;
  const parts = [
    `duTime ${escapeHtml(h.build || h.version || '')}`,
    h.built_at ? `binary built ${escapeHtml(h.built_at)}` : null,
    db ? `database ${fmtSize(db)}` : null,
    repo,
  ].filter(Boolean);

  // The WAL only earns a mention when it is a real share of the total: during
  // a commit it grows, and a number that moves for no visible reason invites
  // more worry than it resolves.
  const walNote = h.wal_bytes > (h.db_bytes || 0) / 10
    ? ` (including ${fmtSize(h.wal_bytes)} of write-ahead log)` : '';
  $('#status').innerHTML = parts.join('<span class="sep">·</span>')
    + (walNote ? `<span class="wal">${escapeHtml(walNote)}</span>` : '');
  $('#status').title = h.built_at
    ? `Binary built ${h.built_at}. Database ${fmtSize(h.db_bytes || 0)}`
      + ` plus ${fmtSize(h.wal_bytes || 0)} of write-ahead log.`
    : '';
}

/** Reflect sign-in state in the header, and offer the way in. */
async function refreshAuth() {
  let a;
  try {
    a = await api('auth');
  } catch {
    return; // an older server, or one that is simply down
  }
  const btn = $('#signin');
  // Hidden entirely when nothing is gated: an affordance that cannot
  // accomplish anything is just a question the user has to answer.
  btn.hidden = !a.required && !a.authenticated;
  btn.textContent = a.authenticated ? '\u{1F513}' : '\u{1F512}';
  btn.title = a.authenticated ? 'Signed in — click to sign out' : 'Sign in to view protected roots';
  btn.classList.toggle('authed', a.authenticated);
  state.authed = a.authenticated;
}

function openSignIn(message) {
  const d = $('#authDialog');
  $('#authErr').hidden = !message;
  $('#authErr').textContent = message || '';
  $('#authToken').value = '';
  d.showModal();
  $('#authToken').focus();
}

async function trySignIn(token) {
  // Verified against the server before being stored, so a typo is reported
  // now rather than as a broken dashboard later.
  const r = await fetch('/api/v1/auth', { headers: { Authorization: `Bearer ${token}` } });
  const j = await r.json().catch(() => ({}));
  if (!j.authenticated) return false;
  setToken(token);
  return true;
}

function wireAuth() {
  $('#signin').addEventListener('click', async () => {
    if (state.authed) {
      setToken('');
      await refreshAuth();
      await boot();
      toast('Signed out.');
    } else {
      openSignIn();
    }
  });

  $('#authCancel').addEventListener('click', () => $('#authDialog').close());

  $('#authForm').addEventListener('submit', async (e) => {
    e.preventDefault();
    const t = $('#authToken').value.trim();
    if (!t) return;
    const ok = await trySignIn(t);
    if (!ok) {
      $('#authErr').hidden = false;
      $('#authErr').textContent = 'That token was not accepted.';
      $('#authToken').select();
      return;
    }
    $('#authDialog').close();
    await refreshAuth();
    await boot();
    toast('Signed in.');
  });
}

/** Choose an axis max and tick interval on binary boundaries.
 *
 * Sizes are powers of two, but a linear axis picks round *decimal* values, so
 * the ticks come out as "953.7 MiB" and "762.9 MiB" — technically correct and
 * unreadable. Stepping on 1/2/5 x a binary unit gives "256 MiB", "512 MiB".
 */
function binaryAxis(maxValue) {
  if (!(maxValue > 0)) return {};
  let unit = 1;
  while (maxValue / unit >= 1024 && unit < 1024 ** 5) unit *= 1024;
  // Drop a unit when the value only just clears it, so 1.2 GiB is stepped in
  // MiB (256/512/768/1024) rather than getting one tick at 1 GiB and a 2 GiB
  // ceiling with nothing in between.
  if (maxValue / unit < 4 && unit > 1) unit /= 1024;
  const steps = [1, 2, 4, 5, 8, 10, 16, 20, 25, 32, 50, 64, 100, 128, 200, 256, 512, 1024];
  const want = (maxValue / unit) / 4;             // aim for ~4-5 ticks
  const step = steps.find((x) => x >= want) ?? 1024;
  const interval = step * unit;
  return { max: Math.ceil(maxValue / interval) * interval, interval };
}

/** Fit a value axis to the band the data actually occupies.
 *
 * A zero-based axis is right for anything whose area encodes magnitude, and
 * wrong for a trend line over a large, slowly-moving total: 94.55 TiB to
 * 94.75 TiB drawn from zero is a flat line pinned near the top of the frame,
 * which says neither how full the disk is nor what the week did. Measured on
 * four real roots, the window span was 1.2%, 0.2%, 100% and 0.0% of the
 * maximum — so no fixed ceiling, the filesystem size included, suits them
 * all. The axis is fitted to the data instead, and the tick labels carry the
 * absolute values that the height no longer does.
 *
 * A line that never moves gets a band invented around it, so it sits in the
 * middle reading as "flat" rather than collapsing to a zero-height axis or
 * being pinned to the frame.
 */
function binaryBand(lo, hi) {
  if (!Number.isFinite(lo) || !Number.isFinite(hi) || !(hi > 0)) return {};
  let span = hi - lo;
  if (span <= 0) {
    span = Math.max(hi * 0.02, 1);
    [lo, hi] = [hi - span, hi + span];
  } else {
    const pad = span * 0.12;
    [lo, hi] = [lo - pad, hi + pad];
  }
  lo = Math.max(lo, 0);
  span = hi - lo;

  let unit = 1;
  while (span / unit >= 1024 && unit < 1024 ** 5) unit *= 1024;
  if (span / unit < 4 && unit > 1) unit /= 1024;
  const steps = [1, 2, 4, 5, 8, 10, 16, 20, 25, 32, 50, 64, 100, 128, 200, 256, 512, 1024];
  const step = steps.find((x) => x >= (span / unit) / 4) ?? 1024;
  const interval = step * unit;
  return {
    min: Math.floor(lo / interval) * interval,
    max: Math.ceil(hi / interval) * interval,
    interval,
  };
}

/** Shared ECharts chrome: hairline grid, recessive axes, muted ink. */
function baseOption() {
  return {
    backgroundColor: 'transparent',
    textStyle: { fontFamily: 'system-ui, -apple-system, "Segoe UI", sans-serif' },
    animationDuration: 260,
    grid: { left: 68, right: 22, top: 18, bottom: 34, containLabel: false },
    xAxis: {
      type: 'time',
      axisLine: { lineStyle: { color: cssVar('--axis'), width: 1 } },
      axisTick: { show: false },
      axisLabel: { color: cssVar('--text-muted'), fontSize: 11, hideOverlap: true },
      splitLine: { show: false },
    },
    yAxis: {
      type: 'value',
      axisLine: { show: false },
      axisTick: { show: false },
      axisLabel: { color: cssVar('--text-muted'), fontSize: 11, formatter: fmtSize },
      splitLine: { lineStyle: { color: cssVar('--grid'), width: 1, type: 'solid' } },
    },
    tooltip: {
      trigger: 'axis',
      axisPointer: { type: 'line', lineStyle: { color: cssVar('--axis'), width: 1 } },
      backgroundColor: cssVar('--surface-1'),
      borderColor: cssVar('--border'),
      textStyle: { color: cssVar('--text-primary'), fontSize: 12 },
      extraCssText: 'box-shadow:0 4px 16px rgba(0,0,0,.16);border-radius:8px;',
    },
  };
}

function chart(id) {
  if (!charts[id]) charts[id] = echarts.init($('#' + id), null, { renderer: 'canvas' });
  return charts[id];
}

function seriesColors() {
  return ['--s1', '--s2', '--s3', '--s4', '--s5', '--s6', '--s7', '--s8'].map(cssVar);
}

// ── overview ───────────────────────────────────────────────────────────

async function loadOverview() {
  return inPane('#pane-used', async () => {
  const gen = loadGen;
  const o = await api('overview', { from: state.window });
  if (!isCurrent(gen)) return;
  state.rootPath = o.path.name;

  // Stated by the server, not read off the end of the chart: the chart is
  // cut to the window, and a window with no scan in it would read zero.
  const used = o.total ?? (o.history.length ? o.history[o.history.length - 1][1] : 0);
  const free = o.fs.free;
  const total = o.fs.total;
  const pct = total ? Math.round(((total - free) / total) * 100) : null;

  const tiles = [
    { k: 'Tracked size', v: fmtSize(used), m: o.path.name },
    {
      k: 'Filesystem', v: pct != null ? `${pct}% full` : '—',
      m: total ? `${fmtSize(free)} free of ${fmtSize(total)}` : 'not recorded',
      cls: pct != null && pct >= 90 ? 'warn' : '',
    },
    forecastTile(o.forecast),
    {
      k: 'Samples', v: String(o.scans),
      m: o.first_scan ? `since ${fmtTime(o.first_scan.at)}` : '—',
    },
  ];
  $('#tiles').innerHTML = tiles.map((t) => `
    <div class="tile">
      <div class="k">${t.k}</div>
      <div class="v">${t.v}</div>
      <div class="m ${t.cls || ''}">${t.m}</div>
    </div>`).join('');

  // One series, so no legend: the caption names it.
  const c = chart('usedChart');
  const pts = o.history.map(([t, b]) => [t * 1000, b]);
  const opt = baseOption();
  opt.grid.top = 26;
  // Folded rather than spread: `history` is every scan in the window with no
  // cap, so `Math.min(...ys)` would pass one argument per scan and blow the
  // call stack on a long window of frequent scans.
  let lo = Infinity, hi = -Infinity;
  for (const [, y] of pts) {
    if (y < lo) lo = y;
    if (y > hi) hi = y;
  }
  // Against the filesystem, the question is how much room is left, so the
  // axis is the disk: zero to its size, whatever that does to the shape of
  // the line. Falls back to fitting when the size was never recorded, rather
  // than drawing an axis to an unknown ceiling.
  const wantFs = state.usedScale === 'fs' && total > 0;
  // Quarters of the disk, not binary boundaries. The ceiling has to be the
  // real size for the height to mean "how full", and rounding it up to the
  // next power of two would put the top gridline somewhere the disk does
  // not reach. Left to itself ECharts divides the range on its own and then
  // adds the ceiling as a stub tick, giving "745.1 GiB" directly under
  // "823.9 GiB"; quartering it lands every gridline on a share of the disk.
  const band = wantFs
    ? { min: 0, max: total, interval: total / 4 }
    : binaryBand(lo, hi);
  Object.assign(opt.yAxis, band);
  // A filled area measures from the baseline, so it only tells the truth
  // when the baseline is zero. Once the axis is fitted to the data the fill
  // would overstate every value by whatever was cut off the bottom, so the
  // series becomes a plain line.
  const zeroBased = !(band.min > 0);
  opt.series = [{
    type: 'line', name: 'Tracked size', data: pts,
    showSymbol: false, symbolSize: 8,
    lineStyle: { width: 2, color: cssVar('--s1') },
    areaStyle: zeroBased ? { color: cssVar('--s1'), opacity: 0.10 } : undefined,
    emphasis: { focus: 'series' },
  }];
  opt.tooltip.formatter = (ps) => {
    const p = ps[0];
    return `<b>${fmtTime(p.value[0] / 1000)}</b><br>${fmtSize(p.value[1])}`;
  };
  c.setOption(opt, true);

  // Counts what is plotted, not what is recorded — the two differ now that
  // the window cuts the chart, and quoting the larger number beside a
  // shorter line is how a chart starts lying.
  const shown = o.history.length;
  $('#usedSub').textContent = o.scans < 2
    ? 'Only one sample so far — a trend appears once duTime has scanned a few times.'
    : shown < 2
      ? `Only ${shown} sample in this window — widen it to see a trend.`
        + ` ${o.scans.toLocaleString()} recorded in all, since ${fmtTime(o.first_scan.at)}.`
      : `${shown.toLocaleString()} samples in this window`
        + (shown < o.scans ? ` of ${o.scans.toLocaleString()} recorded` : '')
        + `, since ${fmtTime(o.history[0][0])}.`
        // Say which scale is in force: an axis that does not start at zero
        // must say so, or the height of the line reads as a proportion of
        // nothing in particular — and one that runs to the filesystem should
        // say that too, so a line that looks flat is not read as stalled.
        + (wantFs
          ? ` Scaled to the whole ${fmtSize(total)} filesystem.`
          : zeroBased ? '' : ' The scale is fitted to the range shown, not to zero.');

  $('#scanWarn').innerHTML = scanNotices(o);

  // Fixed, not inherited: this pane is titled "Biggest gainers" and says it
  // counts a directory's own files, so that is what it asks for whatever the
  // Changes tab happens to be set to.
  await loadGainers('#gainTable', 8, { losers: false, mode: 'exclusive', collapse: true });
  });
}

/** Seconds as a duration to read in a sentence: 45s, 30m, 6h, 2h 15m, 7d.
 *
 * Coarser than `fmtDur` on purpose. That one reports measurements, where the
 * seconds are the point; this one reports schedules and ages, where "every
 * 30m 00s" and "6h 00m old" read like machine output and "every 30m" and "6h
 * old" read like English.
 */
function fmtSpan(sec) {
  if (sec == null || !isFinite(sec)) return '—';
  const s = Math.max(0, Math.round(sec));
  if (s < 90) return `${s}s`;
  if (s < 5400) return `${Math.round(s / 60)}m`;
  if (s < 129600) {
    const h = Math.floor(s / 3600), m = Math.round((s % 3600) / 60);
    return m ? `${h}h ${m}m` : `${h}h`;
  }
  const d = Math.floor(s / 86400), h = Math.round((s % 86400) / 3600);
  return h ? `${d}d ${h}h` : `${d}d`;
}

/** Everything the Overview needs to say before anyone reads a number off it.
 *
 * Ordered by what to do about it, not by severity as such: a disk that is
 * full stops duTime recording anything and has a specific fix, a scan that
 * failed some other way needs the journal, and data that is merely old needs
 * nothing but saying so.
 */
function scanNotices(o) {
  const out = [];
  const f = o.freshness || {};
  const db = o.db || {};
  const age = f.age_s == null ? null : fmtSpan(f.age_s);
  const asOf = f.last_scan_at
    ? `Everything below is from <b>${fmtTime(f.last_scan_at)}</b>, ${age} ago.`
    : '';

  // The database's filesystem has no room left. This is the one failure that
  // silently freezes the whole tool while every number on screen still looks
  // perfectly plausible, so it is stated first and stated plainly.
  const reserve = db.ballast_bytes || 0;
  const low = db.free_bytes != null && db.free_bytes < Math.max(reserve, 16 << 20);
  // `last_error` is cleared by a success, so it says whether scans are
  // failing *now*. The lifetime failure count is not usable here: a root that
  // failed twice last month would wear this banner forever.
  const failing = !!f.last_error;
  if (f.disk_full || (low && failing)) {
    out.push(`<div class="notice critical" role="alert">
      <strong>duTime cannot record new scans: the disk holding its own database is full.</strong>
      ${asOf} Scans are still running and still being thrown away, so the totals below
      will not move until there is room to write them.
      <div class="detail">Free some space on the filesystem holding duTime's database${
        db.free_bytes != null && db.total_bytes
          ? ` — ${fmtSize(db.free_bytes)} free of ${fmtSize(db.total_bytes)}` : ''}.
        Diagnostics — the gear above — says where it lives. duTime picks
        up again by itself on the next scan; it does not need restarting.</div>
      ${reserve && !db.ballast_held ? `<div class="detail">It has already released its
        ${fmtSize(reserve)} reserve so this page would still open — that reserve is gone
        until free space recovers.</div>` : ''}
    </div>`);
  } else if (low) {
    // Not failing yet, but the next commit is the one that will.
    out.push(`<div class="notice" role="status">
      <strong>The disk holding duTime's database is nearly full.</strong>
      ${fmtSize(db.free_bytes)}${db.total_bytes ? ` free of ${fmtSize(db.total_bytes)}` : ' free'}. Below about
      ${fmtSize(Math.max(reserve, 16 << 20))} it stops being able to record scans at all.
    </div>`);
  } else if (f.storage_missing_since) {
    // Retried every minute, so a count would read "the last 2,880 scans
    // failed" over a weekend outage. When it started is the useful fact.
    out.push(`<div class="notice" role="status">
      <strong>Not scanning since ${fmtTime(f.storage_missing_since)}: this root's storage
      is missing.</strong> Nothing is recorded while it is gone, so the files on it are not
      marked deleted. ${asOf} duTime checks every minute and resumes by itself.
      <div class="detail">${escapeHtml(f.last_error || '')}</div>
    </div>`);
  } else if (failing) {
    const n = f.consecutive_failures || 1;
    out.push(`<div class="notice critical" role="alert">
      <strong>The last ${n === 1 ? 'scan' : `${n} scans`} failed.</strong>
      ${asOf}
      <div class="detail">${escapeHtml(f.last_error)}</div>
    </div>`);
  }

  // Old data with nothing visibly broken — the daemon was stopped, the host
  // was asleep, or a walk is simply taking far longer than it used to.
  if (f.stale && !failing) {
    const iv = fmtSpan(f.interval_s);
    const how = f.interval_source === 'schedule'
      ? `This root is set to scan every ${iv}`
      : `This root has no scan schedule here — something else runs its scans, about every ${iv}`;
    out.push(`<div class="notice" role="status">
      <strong>The newest scan is ${age} old.</strong>
      ${how}, so anything past ${fmtSpan(f.stale_after_s)} means a scan has been missed.
      ${f.scanning ? 'One is running right now.' : ''}
      ${f.backed_off ? `<div class="detail">duTime widened the interval to ${iv} on its own
        because scans were taking longer than the ${fmtSpan(f.configured_interval_s)} configured.</div>` : ''}
    </div>`);
  }

  // A scan that could not read part of the tree reports a total that is too
  // low, and a shortfall that is never mentioned is indistinguishable from a
  // real shrink — the one confusion this tool exists to prevent.
  if (o.scan_status === 'partial') {
    out.push(`<div class="notice" role="status">
      <strong>This scan is incomplete.</strong> Some paths could not be read, so
      every total below is lower than the truth. Growth trends are still
      meaningful when the same paths fail each time.
      ${o.scan_error ? `<div class="detail">${escapeHtml(o.scan_error)}</div>` : ''}
      <div class="detail">${permissionAdvice(o)}</div>
    </div>`);
  }
  return out.join('');
}

function forecastTile(f) {
  if (!f || f.status === 'insufficient_history') {
    const n = f && f.needs;
    const m = n
      ? `needs ${n.samples} samples over ${n.span_hours}h — have ${n.have_samples} over ${n.have_span_hours.toFixed(1)}h`
      : 'needs more samples';
    return { k: 'Projected full in', v: 'not yet', m };
  }
  if (f.trend_bytes_per_day == null) {
    return { k: 'Trend', v: '—', m: 'needs more samples' };
  }
  const perDay = f.trend_bytes_per_day;
  if (f.days_to_full == null) {
    return { k: 'Free space trend', v: 'stable', m: `${fmtDelta(Math.round(perDay))}/day`, cls: 'good' };
  }
  const d = f.days_to_full;
  const v = d < 1 ? 'under a day' : d < 400 ? `~${Math.round(d)} days` : 'over a year';
  return {
    k: 'Projected full in', v,
    m: `${fmtDelta(Math.round(perDay))}/day of free space`,
    cls: d < 30 ? 'warn' : '',
  };
}

// ── gainers table ──────────────────────────────────────────────────────

/** The gainers table, as asked for by whoever is asking.
 *
 * It appears on two views, and the direction, attribution mode and
 * ancestor-collapsing are controls belonging to one of them. Reading those
 * out of shared state meant the Changes tab silently re-aimed the Overview:
 * choosing "Shrank" there left the Overview's pane listing what shrank
 * underneath a heading reading "Biggest gainers" and a caption promising
 * what grew the most. A control changes the view it lives in; the summary on
 * the Overview says what it says, so it asks for that.
 */
async function loadGainers(sel, limit, opts) {
  const { losers = false, mode = 'exclusive', collapse = true } = opts || {};
  // The gainers table appears on two views; mark whichever card holds it.
  const pane = sel === '#gainTable' ? '#pane-gainers' : '#pane-changes';
  return inPane(pane, async () => {
  const gen = loadGen;
  const g = await api('gainers', {
    from: state.window, mode,
    limit, losers, collapse,
  });
  if (!isCurrent(gen)) return;
  // Only the Changes table feeds the CSV export, and only it should claim
  // that slot: the Overview's eight-row summary is a different question and
  // must not become what an export of the full table hands over.
  if (sel === '#changesTable') state.lastChanges = g.results;

  const el = $(sel);
  if (!g.results.length) {
    el.innerHTML = `<div class="empty">Nothing ${losers ? 'shrank' : 'grew'} in this window.</div>`;
  } else {
    const rows = g.results.map((r) => `
      <tr>
        <td class="num ${r.delta > 0 ? 'up' : 'down'}">${fmtDelta(r.delta)}</td>
        <td class="path">${escapeHtml(r.path.name)}${r.path.lossy ? ' <span title="filename is not valid UTF-8">⚠</span>' : ''}</td>
      </tr>`).join('');
    el.innerHTML = `<table><thead><tr><th class="num">Change</th><th>Path</th></tr></thead><tbody>${rows}</tbody></table>`;
  }

  const note = g.window_clamped_to_first_scan
    ? ` Tracking only began at ${fmtTime(g.from.at)}, so this covers less than the window asked for.`
    : '';
  const sub = $('#gainSub');
  if (sub && sel === '#gainTable') {
    sub.textContent = `Between ${fmtTime(g.from.at)} and ${fmtTime(g.to.at)}.${note}`;
  }
  return g;
  });
}


// ── diagnostics ────────────────────────────────────────────────────────

let diagTimer = null;

/** Seconds as a short human duration: 5s, 4m 20s, 3h 07m, 6d 4h. */
function fmtDur(sec) {
  if (sec == null || !isFinite(sec)) return '—';
  const s = Math.max(0, Math.round(sec));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, '0')}s`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ${String(Math.floor(s / 60) % 60).padStart(2, '0')}m`;
  return `${Math.floor(s / 86400)}d ${Math.floor(s / 3600) % 24}h`;
}

/** Milliseconds, at the precision the number deserves. */
function fmtMs(ms) {
  if (ms == null) return '—';
  return ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(ms < 60000 ? 2 : 1)} s`;
}


/** Free space where the database lives, and whether the reserve is still there.
 *
 * Two facts that only mean something together: 200 MB free with the reserve
 * held is healthy, and 8 MB free with the reserve spent means duTime has
 * already used its one rescue and the next scan will be dropped.
 */
function diskTile(sv) {
  const fs = sv.db_fs, b = sv.ballast || {};
  if (!fs) return { k: 'Database filesystem', v: '—', m: 'not reported' };
  const reserve = b.configured_bytes || 0;
  const low = fs.avail_bytes < Math.max(reserve, 16 << 20);
  const state = !reserve ? 'no reserve configured'
    : b.held ? `${fmtSize(reserve)} reserve held`
      : `${fmtSize(reserve)} reserve spent`;
  return {
    k: 'Database filesystem',
    v: `${fmtSize(fs.avail_bytes)} free`,
    m: `of ${fmtSize(fs.total_bytes)} · ${state}`,
    cls: low || (reserve && !b.held) ? 'warn' : '',
  };
}

/** The operator view: what this server is, and what the scanner is doing.
 *
 * Polls while it is on screen. "Is a scan running" is the question this page
 * exists to answer and it is only true for a few seconds at a time, so a
 * page that answered it once and went stale would mostly answer it wrongly.
 */
async function loadDiagnostics() {
  const gen = loadGen;
  let d;
  try {
    d = await api('diagnostics', {});
  } catch (e) {
    if (isCurrent(gen)) $('#diagRoots').innerHTML = `<div class="empty">${escapeHtml(e.message)}</div>`;
    return;
  }
  if (!isCurrent(gen) || state.view !== 'diagnostics') return;

  const sv = d.server;
  const tiles = [
    { k: 'Build', v: sv.version, m: sv.build },
    { k: 'Uptime', v: fmtDur(sv.uptime_s), m: `pid ${sv.pid} · built ${escapeHtml(sv.built_at || '—')}` },
    {
      k: 'Database', v: fmtSize(sv.db_bytes),
      m: `${fmtSize(sv.wal_bytes)} write-ahead log`,
    },
    // Headroom where the database lives, which is not necessarily any
    // tracked root's filesystem. If this one fills, duTime stops being able
    // to record anything — and without the reserve, stops being able to open
    // the database even to read what it already has.
    diskTile(sv),
    {
      k: 'Snapshot cache', v: `${sv.cache.snapshots} / ${sv.cache.max_snapshots}`,
      m: `${fmtSize(sv.cache.bytes)} of ${fmtSize(sv.cache.budget_bytes)}`,
    },
  ];
  $('#diagServer').innerHTML = tiles.map((t) => `
    <div class="tile">
      <div class="k">${t.k}</div>
      <div class="v">${escapeHtml(String(t.v))}</div>
      <div class="m${t.cls ? ' ' + t.cls : ''}">${t.m}</div>
    </div>`).join('');

  // Only worth saying when some root is actually protected. On a server
  // with none, "0 hidden" is noise dressed as a security statement.
  const acc = d.access;
  $('#diagAccess').innerHTML = !acc.auth_required
    ? ''
    : `<div class="notice" role="status">
         <strong>${acc.authenticated ? 'Signed in.' : 'Not signed in.'}</strong>
         ${acc.roots_hidden
           ? (acc.roots_hidden === 1
             ? `One protected root is not shown here — not its path, not its
                schedule, not why its scans failed. Sign in to include it.`
             : `${acc.roots_hidden} protected roots are not shown here — not their
                paths, not their schedules, not why their scans failed. Sign in to
                include them.`)
           : 'Every tracked root is shown, including the protected ones.'}
       </div>`;

  const now = sv.now;
  $('#diagRoots').innerHTML = d.roots.length
    ? d.roots.map((r) => diagRoot(r, now)).join('')
    : '<div class="card"><div class="empty">No roots are visible to you.</div></div>';

  $('#diagFoot').textContent =
    `Refreshed ${fmtTime(now)} · updates every few seconds while this page is open.`;

  diagTimer = setTimeout(() => {
    if (state.view === 'diagnostics') loadDiagnostics();
  }, 3000);
}

function diagRoot(r, now) {
  const sch = r.schedule, run = r.running, proc = r.process;

  // A root with no schedule is not idle — nothing is driving it. Worth
  // saying outright, since the symptom is "the numbers stopped updating".
  const state_ = run
    ? `<span class="up">scanning now</span> · started ${fmtTime(run.since)}, ${fmtDur(run.elapsed_s)} ago`
    : !sch
      ? '<span class="goneNote">no scan loop in this process</span>'
      : sch.next_due
        ? `idle · next scan ${fmtDur(sch.next_due - now)} from now (${fmtTime(sch.next_due)})`
        : 'idle · not yet scheduled';

  const rows = (r.recent || []).map((s) => `
    <tr class="${s.status !== 'ok' && s.status !== 'partial' ? 'gone' : ''}">
      <td class="num">${s.scan_id}</td>
      <td>${fmtTime(s.at)}</td>
      <td class="num">${fmtMs(s.duration_ms)}</td>
      <td class="num">${s.events == null ? '—' : fmtCount(s.events)}</td>
      <td class="num">${s.entities == null ? '—' : fmtCount(s.entities)}</td>
      <td>${diagStatus(s.status)}${s.err ? `<div class="detail">${escapeHtml(s.err)}</div>` : ''}</td>
    </tr>`).join('');

  const facts = [
    sch && `interval ${fmtDur(sch.interval_s)}`,
    sch && sch.backed_off
      && `<span class="up">backed off to ${fmtDur(sch.effective_interval_s)}</span>`,
    sch && sch.overruns ? `${sch.overruns} overrun${sch.overruns === 1 ? '' : 's'}` : null,
    `${fmtCount(r.scans.total)} scan${r.scans.total === 1 ? '' : 's'} recorded`,
    r.scans.failed ? `<span class="up">${fmtCount(r.scans.failed)} failed</span>` : null,
    r.scans.first_at && `since ${fmtTime(r.scans.first_at)}`,
    proc && proc.last_attempt_ms != null && `last attempt ${fmtMs(proc.last_attempt_ms)}`,
    // What the next scan is checked against: a root that turns up on a
    // different filesystem is refused rather than recorded as emptied.
    r.storage && `on ${escapeHtml(r.storage.fstype || '?')}${
      // Virtual filesystems name themselves as their source: "tmpfs tmpfs".
      r.storage.source && r.storage.source !== 'none' && r.storage.source !== r.storage.fstype
        ? ` ${escapeHtml(r.storage.source)}` : ''} at ${escapeHtml(r.storage.mount_point)}`,
  ].filter(Boolean).join(' · ');

  return `
    <div class="card">
      <figcaption>
        <h2>${escapeHtml(r.path.name)}${r.protected ? ' <span class="goneNote">protected</span>' : ''}</h2>
        <p class="sub">${state_}</p>
      </figcaption>
      <p class="sub">${facts}</p>
      ${proc && proc.storage_missing_since
        ? `<div class="notice" role="status"><strong>Not scanning since
             ${fmtTime(proc.storage_missing_since)}: the root's storage is missing.</strong>
             Nothing is being recorded, so the history is not marked deleted. Checking again
             every minute.
             <div class="detail">${escapeHtml(proc.last_error || '')}</div></div>`
        : proc && proc.last_error
          ? `<div class="notice" role="status"><strong>Last scan attempt failed.</strong>
               <div class="detail">${escapeHtml(proc.last_error)}</div></div>`
          : ''}
      <div class="listing diag"><table>
        <thead><tr>
          <th class="num">Scan</th><th>Started</th><th class="num">Took</th>
          <th class="num">Events</th><th class="num">Entities</th><th>Status</th>
        </tr></thead>
        <tbody>${rows || '<tr><td colspan="6">No scans recorded yet.</td></tr>'}</tbody>
      </table></div>
    </div>`;
}

function diagStatus(st) {
  if (st === 'ok') return '<span class="down">ok</span>';
  // Anything that is not 'ok' changes how the numbers should be read, so it
  // is coloured like a change rather than printed as a word.
  return `<span class="up">${escapeHtml(st)}</span>`;
}

function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) =>
    ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
}

// ── explorer ───────────────────────────────────────────────────────────

async function loadScans() {
  const s = await api('scans', { limit: 2000 });
  state.scans = s.scans;
  const sl = $('#timeSlider');
  sl.max = Math.max(0, state.scans.length - 1);
  if (state.scanIdx > sl.max) state.scanIdx = sl.max;
  sl.value = state.scanIdx;
  updateTimeLabel();

  const opts = state.scans.map((s, i) =>
    `<option value="${s.scan_id}">${fmtTime(s.at)}</option>`).join('');
  $('#diffFrom').innerHTML = opts;
  $('#diffTo').innerHTML = opts;
  if (state.scans.length) {
    const has = (v) => v && state.scans.some((s) => String(s.scan_id) === String(v));
    $('#diffFrom').value = has(state.diffFrom) ? state.diffFrom : state.scans[0].scan_id;
    $('#diffTo').value = has(state.diffTo)
      ? state.diffTo
      : state.scans[state.scans.length - 1].scan_id;
    syncDiffBounds();
  }
}

/** Keep the comparison window pointing forwards.
 *
 * A window running backwards renders a picture that is internally correct
 * and reads as a lie: every growth appears as a shrink, in the one view
 * whose entire content is which way things moved. Nothing prevented it,
 * and nothing about the result announced it.
 *
 * The impossible options are disabled rather than silently swapped, so the
 * control states its constraint up front instead of correcting a choice
 * after it is made — and `scans` is ordered oldest first, so position in
 * the list is chronological order.
 */
function syncDiffBounds() {
  const f = $('#diffFrom'), t = $('#diffTo');
  const n = state.scans.length;
  // One scan is not a comparison. Leave both alone rather than disabling
  // every option and presenting a control that cannot be used at all.
  if (n < 2) return;

  // A scan with nothing after it can never start a window.
  Array.from(f.options).forEach((o, i) => { o.disabled = i >= n - 1; });
  if (f.selectedIndex >= n - 1) f.selectedIndex = n - 2;

  const fi = f.selectedIndex;
  Array.from(t.options).forEach((o, i) => { o.disabled = i <= fi; });
  // A disabled option stays selected in every browser, so moving "from"
  // forward has to carry "to" with it rather than strand it behind.
  if (t.selectedIndex <= fi) t.selectedIndex = fi + 1;
}

function currentScan() {
  return state.scans[state.scanIdx];
}

function updateTimeLabel() {
  const s = currentScan();
  const isLast = state.scanIdx === state.scans.length - 1;
  $('#timeLabel').textContent = s ? (isLast ? `now (${fmtTime(s.at)})` : fmtTime(s.at)) : '—';
}

/** Ordinal blue ramp keyed to nesting depth.
 *
 * Depth is genuinely ordered, so an ordinal ramp is the right encoding — and
 * it keeps the treemap off categorical hues, which would be unreadable here:
 * treemap tiles touch each other arbitrarily, so every pair of colours would
 * have to clear the all-pairs CVD floors, and only three of the eight slots do.
 * Area carries magnitude; the nested rectangles carry hierarchy.
 */
function depthColors() {
  return ['--o1', '--o2', '--o3', '--o4', '--o5'].map(cssVar);
}

async function loadTreemap() {
  return inPane('#pane-treemap', async () => {
  const gen = loadGen;
  const s = currentScan();
  const t = await api('tree', {
    path: state.path, at: s ? `scan:${s.scan_id}` : 'now', depth: 4, limit: 300,
  });
  // Superseded while in flight: this tree belongs to the root the user has
  // already moved off, and drawing it would contradict the picker.
  if (!isCurrent(gen)) return;
  state.path = t.path.name;
  renderCrumbs();

  const ramp = depthColors();
  // `⟨other⟩` and the own-files bucket stand for many entries at once, so they
  // get no path: inventing one would name a directory that does not exist.
  const synthetic = (k) => k === 'other' || k === 'own';
  const paint = (node, d, path) => {
    const color = synthetic(node.kind) ? cssVar('--s-other') : ramp[Math.min(d, ramp.length - 1)];
    const out = {
      name: node.name, value: node.value, itemStyle: { color },
      _kind: node.kind, _files: node.files, _lossy: node.lossy,
      _path: synthetic(node.kind) ? null : path,
    };
    if (node.children) {
      out.children = node.children.map((c) =>
        paint(c, d + 1, synthetic(c.kind) ? null : joinPath(path, [c.name])));
    }
    return out;
  };

  const c = chart('treemap');
  c.setOption({
    backgroundColor: 'transparent',
    textStyle: { fontFamily: 'system-ui, -apple-system, "Segoe UI", sans-serif' },
    tooltip: {
      backgroundColor: cssVar('--surface-1'),
      borderColor: cssVar('--border'),
      textStyle: { color: cssVar('--text-primary'), fontSize: 12 },
      extraCssText: 'box-shadow:0 4px 16px rgba(0,0,0,.16);border-radius:8px;'
        + 'max-width:440px;white-space:normal;word-break:break-all;',
      // Hovering is how you find out which one of four `config` directories
      // you are looking at, so it names the whole path. The synthesised
      // buckets keep their own label, having no path to give.
      formatter: (p) => {
        if (!p.data) return '';
        const files = p.data._files != null ? `<br><span style="color:${cssVar('--text-muted')}">${p.data._files.toLocaleString()} files</span>` : '';
        return `<b>${escapeHtml(p.data._path ?? p.name)}</b><br>${fmtSize(p.value)}${files}`;
      },
    },
    series: [{
      type: 'treemap',
      roam: false,
      // Squarified layout with a visible gap rather than a stroke: a 2px
      // surface gap separates fills without adding a border to every mark.
      squareRatio: 1.618,
      nodeClick: false,
      breadcrumb: { show: false },
      itemStyle: { borderColor: cssVar('--surface-1'), borderWidth: 2, gapWidth: 2 },
      upperLabel: {
        show: true, height: 20, color: cssVar('--text-primary'),
        fontSize: 11, fontWeight: 560, overflow: 'truncate',
      },
      label: {
        show: true, fontSize: 11, color: '#fff', overflow: 'truncate',
        formatter: (p) => (p.value > 0 ? `${p.name}\n${fmtSize(p.value)}` : p.name),
      },
      labelLayout: labelIfItFits,

      levels: [
        { itemStyle: { borderWidth: 0, gapWidth: 2 } },
        { itemStyle: { gapWidth: 2 } },
        { itemStyle: { gapWidth: 1 } },
        { itemStyle: { gapWidth: 1 } },
      ],
      data: t.node.children
        ? t.node.children.map((n) => paint(n, 1, joinPath(t.path.name, [n.name])))
        : [paint(t.node, 1, t.path.name)],
    }],
  }, true);

  c.off('click');
  c.on('click', (p) => {
    if (!p.data || p.data._kind === 'other' || p.data._kind === 'own') return;
    const parts = p.treePathInfo.slice(1).map((n) => n.name);
    state.path = joinPath(t.path.name, parts);
    loadTreemap();
    loadListing();
    loadSeries();
  });

  return t;
  });
}

function joinPath(base, parts) {
  return parts.length ? base.replace(/\/$/, '') + '/' + parts.join('/') : base;
}

function renderCrumbs() {
  const rootPath = state.rootPath || '/';
  const rel = (state.path || rootPath).slice(rootPath.length).split('/').filter(Boolean);
  const items = [{ label: rootPath, path: rootPath }];
  let acc = rootPath;
  for (const seg of rel) {
    acc = acc.replace(/\/$/, '') + '/' + seg;
    items.push({ label: seg, path: acc });
  }
  $('#crumbs').innerHTML = items.map((it, i) =>
    `${i ? '<span class="sep">/</span>' : ''}<button data-path="${escapeHtml(it.path)}">${escapeHtml(it.label)}</button>`
  ).join('');
  $$('#crumbs button').forEach((b) => b.addEventListener('click', () => {
    state.path = b.dataset.path;
    loadTreemap();
    loadListing();
    loadSeries();
  }));
}

async function loadSeries() {
  return inPane('#pane-series', async () => {
  const gen = loadGen;
  let s;
  try {
    s = await api('series', { path: state.path, from: state.window, children: 8 });
  } catch (e) {
    if (!isCurrent(gen)) return;
    chart('seriesChart').clear();
    $('#seriesTable').innerHTML = `<div class="empty">${escapeHtml(e.message)}</div>`;
    return;
  }
  if (!isCurrent(gen)) return;
  $('#seriesTitle').textContent = `Composition of ${s.path.name}`;

  const colors = seriesColors();
  const times = s.times.map((t) => t * 1000);
  const series = s.bands.map((b, i) => ({
    name: b.name,
    type: 'line',
    stack: 'total',
    // A 2px surface-coloured line between stacked fills is the gap spec:
    // separation without drawing a border around every mark.
    lineStyle: { width: 2, color: cssVar('--surface-1') },
    areaStyle: { color: b.synthetic ? cssVar('--s-other') : colors[i % 8], opacity: 0.92 },
    itemStyle: { color: b.synthetic ? cssVar('--s-other') : colors[i % 8] },
    showSymbol: false,
    emphasis: { focus: 'series' },
    data: b.points.map((v, k) => [times[k], v]),
  }));

  const opt = baseOption();
  opt.grid.top = 12;
  opt.grid.bottom = 62;
  const stackMax = times.length
    ? Math.max(...times.map((_, k) => s.bands.reduce((a, b) => a + (b.points[k] || 0), 0)))
    : 0;
  Object.assign(opt.yAxis, binaryAxis(stackMax));
  opt.legend = {
    bottom: 0, type: 'scroll',
    textStyle: { color: cssVar('--text-secondary'), fontSize: 11 },
    icon: 'roundRect', itemWidth: 10, itemHeight: 10,
  };
  opt.series = series;
  opt.tooltip.formatter = (ps) => {
    if (!ps.length) return '';
    const rows = ps.slice().reverse()
      .map((p) => `<div style="display:flex;gap:10px"><span style="flex:1">${p.marker} ${escapeHtml(p.seriesName)}</span><b>${fmtSize(p.value[1])}</b></div>`)
      .join('');
    return `<b>${fmtTime(ps[0].value[0] / 1000)}</b>${rows}`;
  };
  chart('seriesChart').setOption(opt, true);

  // Table view: the accessible twin, and the relief for the light-mode
  // categorical slots that sit below 3:1 against the surface.
  const last = (b) => (b.points.length ? b.points[b.points.length - 1] : 0);
  const first = (b) => (b.points.length ? b.points[0] : 0);
  $('#seriesTable').innerHTML = `<table><thead><tr>
      <th>Child</th><th class="num">At start</th><th class="num">Now</th><th class="num">Change</th>
    </tr></thead><tbody>${s.bands.map((b, i) => {
      const d = last(b) - first(b);
      const sw = b.synthetic ? cssVar('--s-other') : colors[i % 8];
      return `<tr>
        <td><span class="swatch" style="background:${sw}"></span>${escapeHtml(b.name)}</td>
        <td class="num">${fmtSize(first(b))}</td>
        <td class="num">${fmtSize(last(b))}</td>
        <td class="num ${d > 0 ? 'up' : d < 0 ? 'down' : ''}">${fmtDelta(d)}</td>
      </tr>`;
    }).join('')}</tbody></table>`;
  });
}

// ── directory listing ──────────────────────────────────────────────────

/** An inline sparkline as plain SVG.
 *
 * One tiny SVG per row rather than a chart instance per row: a directory with
 * 200 children would otherwise mean 200 ECharts instances, each with its own
 * canvas and resize observer.
 *
 * Both scales measure **movement**, and differ only in whose movement sets
 * the height. Every row is drawn from its own low point, so a 400 GB
 * directory and a 4 MB one are compared on how much they moved rather than
 * on how big they are — the Size column already answers how big.
 *
 * **Per row** (`swing` omitted) gives each row its own full height. It shows
 * *shape*: a directory quietly doubling from 40 MB looks as dramatic as one
 * adding 400 GB, which is exactly what you want when hunting for something
 * starting to run away.
 *
 * **Shared** takes one `swing` — the largest movement on the page — so the
 * biggest mover fills the cell top to bottom and everything else is drawn to
 * that same ruler. A row that moved a tenth as much is a tenth as tall.
 *
 * The height deliberately spans movement rather than starting at zero. An
 * axis from zero would put every row's line at its absolute size, where the
 * interesting 20 GB of growth on a 400 GB volume is a 5% wiggle near the top
 * and the row that actually matters is invisible.
 *
 * The swing is peak-to-trough, not first-to-last, and it has to be: a
 * directory that gained 700 GB and gave it back nets zero but still needs
 * 700 GB of vertical room, and a scale that did not allow for it would clip
 * the line straight out of the cell.
 *
 * In neither mode is the magnitude left to the picture: the size and change
 * columns carry the real figures and the row title gives both the range and
 * the swing.
 */
function sparkSvg(vals, swing = null, w = 132, h = 24) {
  const pad = 2;
  if (!vals || vals.length === 0) return '';
  const min = Math.min(...vals);
  const own = Math.max(...vals) - min;
  const span = swing ?? own;
  const iw = w - pad * 2, ih = h - pad * 2;

  // A row that never moved gets a muted rule, in either mode. On the shared
  // ruler it would otherwise draw as a live line along the floor, which reads
  // as data when the point is that there is none — and "didn't move" should
  // look the same whichever scale you are on. It sits at the floor there,
  // because that is where the shared scale genuinely puts it, and mid-cell in
  // per-row mode, where the cell has no vertical meaning at all.
  if (own === 0 || span === 0) {
    const y = (span === 0 || swing == null ? h / 2 : h - pad).toFixed(1);
    return `<svg class="spark" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}" aria-hidden="true">`
      + `<line x1="${pad}" y1="${y}" x2="${w - pad}" y2="${y}" `
      + `stroke="var(--text-muted)" stroke-width="1.5" stroke-linecap="round" opacity="0.55"/></svg>`;
  }

  const x = (i) => pad + (vals.length === 1 ? iw : (i * iw) / (vals.length - 1));
  const y = (v) => pad + ih - ((v - min) / span) * ih;
  const pts = vals.map((v, i) => `${x(i).toFixed(1)},${y(v).toFixed(1)}`).join(' ');
  const area = `${pad},${(h - pad).toFixed(1)} ${pts} ${(w - pad).toFixed(1)},${(h - pad).toFixed(1)}`;
  const lx = x(vals.length - 1).toFixed(1), ly = y(vals[vals.length - 1]).toFixed(1);

  return `<svg class="spark" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}" aria-hidden="true">`
    + `<polygon points="${area}" fill="var(--s1)" opacity="0.12"/>`
    + `<polyline points="${pts}" fill="none" stroke="var(--s1)" stroke-width="1.5" `
    + `stroke-linejoin="round" stroke-linecap="round"/>`
    + `<circle cx="${lx}" cy="${ly}" r="2" fill="var(--s1)"/></svg>`;
}

const KIND_ICON = { dir: '\u{1F4C1}', file: '\u{1F4C4}', symlink: '\u{21B3}', other: '\u{2022}' };

async function loadListing() {
  return inPane('#pane-contents', async () => {
  const gen = loadGen;
  let d;
  try {
    // Deliberately no `at`: the listing answers "what is here now, and how
    // did it change over the window". The time slider belongs to the blocks
    // pane and moves only that.
    d = await api('listing', { path: state.path, from: state.window, points: 40, limit: 400 });
  } catch (e) {
    if (!isCurrent(gen)) return;
    $('#listing').innerHTML = `<div class="empty">${escapeHtml(e.message)}</div>`;
    return;
  }
  // Superseded while in flight: this is another root's directory listing and
  // must not be painted under the new root's name.
  if (!isCurrent(gen)) return;

  const rows = d.rows.slice();
  const key = state.listSort;
  rows.sort((a, b) => {
    const v = key === 'name'
      ? String(a.name).localeCompare(String(b.name))
      : (a[key] ?? 0) - (b[key] ?? 0);
    return state.listDesc ? -v : v;
  });

  const sortAttr = (k) =>
    state.listSort === k ? ` aria-sort="${state.listDesc ? 'descending' : 'ascending'}"` : '';

  // How far a row travelled between its low and high point. Peak-to-trough
  // rather than start-to-end, so a spike that came and went still reserves
  // the room it needs instead of being clipped out of the cell.
  const swingOf = (r) =>
    r.spark && r.spark.length ? Math.max(...r.spark) - Math.min(...r.spark) : 0;

  // One ruler for the page, set by the biggest mover on it — that row fills
  // its cell top to bottom and every other is drawn to the same scale.
  // Measured over the rows actually shown, so re-sorting or truncating cannot
  // leave the scale pinned to something off screen.
  const shared = state.sparkScale === 'absolute';
  const biggest = shared ? Math.max(0, ...rows.map(swingOf)) : 0;
  const scale = shared ? biggest : null;

  const body = rows.map((r) => {
    const dirish = r.kind === 'dir';
    // The swing is what the picture encodes, so name it — otherwise a row
    // that spiked and came back reads as a mystery.
    const range = r.spark && r.spark.length
      ? `${fmtSize(r.spark[0])} → ${r.gone ? 'deleted' : fmtSize(r.spark[r.spark.length - 1])}`
        + ` · moved ${fmtSize(swingOf(r))}`
        + (shared ? ` of ${fmtSize(biggest)} full height` : '')
      : '';
    // Counts come from the tree, so an entry that is gone has none — the
    // API omits them rather than sending zero, which would read as "it was
    // empty" instead of "it is not there any more". The cell itself already
    // says "gone" for those rows, but the tooltip beside it is built for
    // every row, so absence has to be tolerated here and not assumed away
    // from `kind` alone: a deleted directory is still a directory.
    const counted = dirish && r.dirs != null;
    const count = counted ? `${fmtCount(r.dirs)} dirs, ${fmtCount(r.files)} files` : '';
    const countExact = counted
      ? `${r.dirs.toLocaleString()} directories, ${r.files.toLocaleString()} files`
      : '';
    // Something deleted inside the window still gets a row. It is usually
    // the answer to "why did this directory spike and come back": the thing
    // that caused it is, by definition, no longer here to be listed.
    //
    // Struck through, not merely greyed: the point is that it is gone, and
    // the peak it reached is said outright, because for a file created and
    // deleted inside the window that is the only number describing how much
    // space it was taking. Its own size is zero and sorts as zero.
    // A location that has been deleted and remade is one row, and the count
    // says so — it is why the trend drops to the floor and climbs back.
    const gens = r.generations > 1
      ? `<span class="goneNote">recreated ${r.generations - 1}×</span>` : '';
    const note = r.gone
      ? `<span class="goneNote">deleted${r.peak ? ` · peaked ${fmtSize(r.peak)}` : ''}</span>`
      : gens;
    const nameCell =
      (r.gone ? `<s>${escapeHtml(r.name)}</s>` : escapeHtml(r.name)) + note;
    const open = dirish && !r.gone;
    return `<tr class="${open ? 'clickable' : ''}${r.gone ? ' gone' : ''}" data-name="${escapeHtml(r.name)}" data-dir="${dirish}"${open ? ' tabindex="0"' : ''}>
      <td class="name" title="${escapeHtml(r.name)}${r.gone ? ' — deleted during this window' : ''}">
        <span class="ico">${KIND_ICON[r.kind] || ''}</span>${nameCell}${r.lossy ? ' <span title="filename is not valid UTF-8">⚠</span>' : ''}
      </td>
      <td class="num sz">${r.gone ? '—' : fmtSize(r.size)}</td>
      <td class="num dl ${r.delta > 0 ? 'up' : r.delta < 0 ? 'down' : ''}">${r.delta ? fmtDelta(r.delta) : '—'}</td>
      <td class="trend" title="${range}">${sparkSvg(r.spark, scale)}</td>
      <td class="num ct" title="${countExact}">${r.gone ? (r.died_at ? `gone ${fmtDate(r.died_at)}` : 'gone') : count}</td>
    </tr>`;
  }).join('');

  // Pinned above the sorted rows, never sorted into them: it is navigation,
  // not data. The breadcrumbs can do this too, but the eye is already in the
  // table when you decide you went the wrong way.
  // Deliberately no size or change: a figure in a size column that is sorted
  // descending, sitting above a smaller child, reads as a broken sort. The
  // parent's numbers go in the tooltip, where they inform without competing.
  const up = d.parent
    ? `<tr class="updir clickable" data-path="${escapeHtml(d.parent.path.name)}" tabindex="0"
           title="Up to ${escapeHtml(d.parent.path.name)} — ${fmtSize(d.parent.size)}">
         <td class="name">
           <span class="ico">\u{21B0}</span>..<span class="upname">${escapeHtml(d.parent.name)}</span>
         </td>
         <td class="num sz"></td><td class="num dl"></td>
         <td class="trend"></td><td class="num ct"></td>
       </tr>`
    : '';

  const own = d.own && d.own.size > 0
    ? `<tr class="own">
         <td class="name">files in this directory${d.own.files ? ` (${fmtCount(d.own.files)})` : ''}</td>
         <td class="num sz">${fmtSize(d.own.size)}</td>
         <td class="num dl ${d.own.delta > 0 ? 'up' : d.own.delta < 0 ? 'down' : ''}">${d.own.delta ? fmtDelta(d.own.delta) : '—'}</td>
         <td class="trend"></td><td class="num ct"></td>
       </tr>`
    : '';

  // Say whether the hidden ones matter. The listing keeps everything that
  // moved and fills the rest with the largest, so "unchanged" is usually the
  // honest and reassuring word; when even that overflowed, say so plainly
  // rather than implying nothing was missed.
  const more = d.truncated
    ? `<div class="more">${d.truncated.toLocaleString()} `
      + (d.truncated_changed
        ? `more entries not shown, ${d.truncated_changed.toLocaleString()} of which changed`
        : 'unchanged entries not shown')
      + '</div>'
    : '';

  $('#listing').innerHTML = rows.length || own || up
    ? `<div class="listing"><table>
        <thead><tr>
          <th class="name sortable"${sortAttr('name')} data-sort="name">Name</th>
          <th class="num sz sortable"${sortAttr('size')} data-sort="size">Size</th>
          <th class="num dl sortable"${sortAttr('delta')} data-sort="delta">Change</th>
          <th class="trend">Trend</th>
          <th class="num ct">Contents</th>
        </tr></thead>
        <tbody>${up}${body}${own}</tbody>
      </table>${more}</div>`
    : '<div class="empty">This directory is empty, or everything in it is below the tracking threshold.</div>';

  $('#listSub').textContent =
    `${rows.length.toLocaleString()} entries · trend covers ${fmtTime(d.from.at)} to ${fmtTime(d.to.at)}`
    + (d.window_clamped_to_first_scan ? ' (all the history there is)' : '')
    // A shared scale is only readable if you are told what it is.
    + (shared
      ? ` · trends share one scale, full height = ${fmtSize(biggest)} of movement`
      : ' · each trend scaled to its own movement');

  $$('#listing tr.clickable').forEach((tr) => {
    const go = () => {
      state.path = tr.dataset.path
        ?? joinPath(state.path || state.rootPath, [tr.dataset.name]);
      loadTreemap();
      loadListing();
      loadSeries();
    };
    tr.addEventListener('click', go);
    tr.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); go(); }
    });
  });

  $$('[data-spark]').forEach((b) => b.classList.toggle('on', b.dataset.spark === state.sparkScale));
  $$('[data-used]').forEach((b) => b.classList.toggle('on', b.dataset.used === state.usedScale));

  $$('#listing th.sortable').forEach((th) => th.addEventListener('click', () => {
    const k = th.dataset.sort;
    if (state.listSort === k) state.listDesc = !state.listDesc;
    else { state.listSort = k; state.listDesc = k !== 'name'; }
    loadListing();
  }));
  });
}

// ── diff treemap ───────────────────────────────────────────────────────

/** Map a relative change to the diverging ramp.
 *
 * Blue <-> red with a neutral grey midpoint, not red/green: red and green are
 * the classic dichromat trap, while this pair separates by Delta E 20-26 under
 * both protan and deutan simulation. Lightness also steps monotonically out
 * from the middle, and every tile carries a signed label, so the reading
 * survives greyscale printing and colour blindness alike.
 */
/** Label a tile only when the whole label fits inside it.
 *
 * A tile sized for "The_Black..." says less than an unlabelled tile does: it
 * costs a glance to read and yields nothing, and several hundred of them is
 * the clutter that hides the few tiles worth looking at. The previous guard
 * was a size threshold, which cannot know how long the text is — every tile
 * past 54px got a label and then had it cut to whatever fitted, down to a
 * single letter.
 *
 * `labelRect` is the text measured before truncation, so this is a fit test
 * rather than a guess at how many characters will survive. It also covers
 * the bands drawn above parent tiles, which had no guard at all and produced
 * most of the single-letter noise.
 *
 * Nothing is lost by staying silent: the tile keeps its colour, its area and
 * its tooltip.
 */
/** Measure text in the font the charts actually draw in. */
const measureLabel = (() => {
  const c = document.createElement('canvas').getContext('2d');
  return (text, font) => {
    c.font = font;
    return c.measureText(text).width;
  };
})();

const TREEMAP_FONT = '11px system-ui, -apple-system, "Segoe UI", sans-serif';

/** Blank the band above a parent tile when its name will not fit inside it.
 *
 * ECharts routes leaf labels through `labelLayout`, where the fit test
 * lives, but not the bands above tiles that have children — measured on a
 * real chart, 180 of its 190 nodes reached `labelLayout` and the ten it
 * skipped were exactly the ones with children. Those bands went on showing
 * the first few characters of a name over a tile too narrow to hold it,
 * which is most of what makes a deep treemap look like noise.
 *
 * Tile geometry only exists once a layout has run, so this measures the
 * drawn chart and then re-renders with the offending bands blanked. Hiding
 * a label cannot change the layout, so it settles in a single extra pass.
 *
 * Reaching into the laid-out tree is the only way to learn a tile's width;
 * it is wrapped so that if a future ECharts moves it, the chart simply
 * keeps the labels it already has instead of failing to draw.
 */
function hideCrampedUpperLabels(chart) {
  let root;
  try {
    root = chart.getModel().getSeriesByIndex(0).getData().tree.root;
  } catch (e) {
    return;
  }
  if (!root) return;

  // Keyed by `dataIndex` rather than by name or by path: names repeat across
  // a tree, and a path assembled here has to agree exactly with the one the
  // formatter is handed, down to whether the unnamed root counts as a
  // segment. The index is the one identifier both sides already share.
  const cramped = new Set();
  const walk = (node) => {
    const kids = node.children || [];
    if (kids.length) {
      const box = node.getLayout && node.getLayout();
      if (box && measureLabel(node.name, TREEMAP_FONT) + 16 > box.width) {
        cramped.add(node.dataIndex);
      }
    }
    kids.forEach(walk);
  };
  walk(root);
  if (!cramped.size) return;

  chart.setOption({
    series: [{
      upperLabel: {
        formatter: (p) => (cramped.has(p.dataIndex) ? '' : p.name),
      },
    }],
  });
}

function labelIfItFits(p) {
  const r = p.rect, l = p.labelRect;
  // The margin is wider than it looks like it needs to be on purpose.
  // ECharts decides to truncate using its own internal padding, so a label
  // clearing the tile by a hair is still cut by the renderer — measured:
  // "The_Blacklist" at 71.9px in an 80.2px tile came out as "The_Black...".
  // Leaving a real gutter keeps this test and the renderer agreeing, which
  // is what stops an ellipsis appearing at all.
  const fits = r && l && l.width + 16 <= r.width && l.height + 8 <= r.height;
  return { fontSize: fits ? 11 : 0 };
}

function divergingColor(delta, before) {
  if (delta === 0) return cssVar('--d0');
  const base = Math.max(before, Math.abs(delta), 1);
  const r = Math.abs(delta) / base;
  const step = r < 0.05 ? 1 : r < 0.4 ? 2 : 3;
  return cssVar(delta > 0 ? `--u${step}` : `--d${step}`);
}

async function loadDiff() {
  return inPane('#pane-diff', async () => {
  const gen = loadGen;
  const from = $('#diffFrom').value, to = $('#diffTo').value;
  if (!from || !to) return;
  let d;
  try {
    d = await api('diff', { from: `scan:${from}`, to: `scan:${to}`, depth: 4, limit: 300 });
  } catch (e) { if (isCurrent(gen)) toast(e.message); return; }
  if (!isCurrent(gen)) return;

  // The full path is threaded down rather than rebuilt from the tile's
  // ancestry at hover time: the displayed name carries a " (deleted)" suffix,
  // which reassembling a path from labels would splice into the middle of it.
  const paint = (n, path) => {
    const o = {
      // Area is max(before, after) so a deleted directory still occupies the
      // space it used to, instead of silently vanishing from the picture.
      name: n.gone ? `${n.name} (deleted)` : n.name,
      value: n.value,
      itemStyle: { color: divergingColor(n.delta, n.before) },
      _delta: n.delta, _before: n.before, _after: n.after, _gone: n.gone,
      _path: path,
    };
    // A tile that did not move is scale, not an answer. It is drawn so the
    // things that did move can be read against something, and naming it
    // spends attention on the one tile the view is certain is not what you
    // came for. Worse, which of them got named came down to nothing but the
    // length of the name: "FBI" fitted where "The_Blacklist" did not, so an
    // arbitrary handful of unchanged directories were labelled and the rest
    // were not. Their names are still a hover away.
    if (!n.delta) o.label = { show: false };
    if (n.children) o.children = n.children.map((c) => paint(c, joinPath(path, [c.name])));
    return o;
  };

  chart('diffmap').setOption({
    backgroundColor: 'transparent',
    textStyle: { fontFamily: 'system-ui, -apple-system, "Segoe UI", sans-serif' },
    tooltip: {
      backgroundColor: cssVar('--surface-1'),
      borderColor: cssVar('--border'),
      textStyle: { color: cssVar('--text-primary'), fontSize: 12 },
      // A path is long and has nowhere to wrap on its own, so let it break
      // and cap the width, rather than let one deep tile stretch the tooltip
      // off the side of the chart.
      extraCssText: 'box-shadow:0 4px 16px rgba(0,0,0,.16);border-radius:8px;'
        + 'max-width:440px;white-space:normal;word-break:break-all;',
      // The whole path, not the leaf name. Two tiles named `movie.mkv` in
      // different directories are the common case in a media tree, and the
      // name alone cannot tell you which one grew — which is the only thing
      // the hover is there to answer.
      // A treemap's outermost container is drawn behind the tiles and is
      // hoverable wherever they do not reach — measured: 7 of 59 points
      // along one sweep of the plot. It holds none of these fields, so it
      // was answering with "NaN B -> NaN B" under a blank name.
      formatter: (p) => (!p.data || p.data._before == null ? '' :
        `<b>${escapeHtml(p.data._path ?? p.name)}</b>`
        + (p.data._gone ? ' <span style="opacity:.7">(deleted)</span>' : '')
        + `<br>${fmtSize(p.data._before)} → ${fmtSize(p.data._after)}<br>`
        + `<b>${fmtDelta(p.data._delta)}</b>`),
    },
    series: [{
      type: 'treemap',
      roam: false, nodeClick: false, squareRatio: 1.618,
      breadcrumb: { show: false },
      itemStyle: { borderColor: cssVar('--surface-1'), borderWidth: 2, gapWidth: 2 },
      upperLabel: { show: true, height: 20, color: cssVar('--text-primary'), fontSize: 11, overflow: 'truncate' },
      label: {
        show: true, fontSize: 11, color: cssVar('--text-primary'), overflow: 'truncate',
        // The signed figure is the secondary encoding: colour is never the
        // only thing saying which way a tile moved.
        formatter: (p) => (p.data._delta ? `${p.name}\n${fmtDelta(p.data._delta)}` : p.name),
      },
      labelLayout: labelIfItFits,

      // The node being compared is `d.path`; the tiles are its children, so
      // each starts one segment below it. A leaf root is that path itself.
      data: d.node.children
        ? d.node.children.map((c) => paint(c, joinPath(d.path.name, [c.name])))
        : [paint(d.node, d.path.name)],
    }],
  }, true);
  hideCrampedUpperLabels(chart('diffmap'));
  });
}

// ── wiring ─────────────────────────────────────────────────────────────

async function refresh() {
  newLoad();
  return busy(async () => {
  try {
    if (state.view === 'overview') await loadOverview();
    else if (state.view === 'explorer') { await loadTreemap(); await loadListing(); await loadSeries(); }
    else if (state.view === 'changes') {
      await loadGainers('#changesTable', 100, {
        losers: state.dir === 'losers', mode: state.mode, collapse: state.collapse,
      });
    }
    else if (state.view === 'compare') await loadDiff();
    else if (state.view === 'diagnostics') await loadDiagnostics();
  } catch (e) {
    // A 401 has an answer, so offer it rather than reporting a dead end.
    if (e.needsAuth) openSignIn(e.message);
    else toast(e.message);
  }
  });
}

/** Encode the current view in the URL so it can be shared or reloaded.
 *
 * Pasting a link to exactly what you are looking at is most of what makes a
 * diagnostic tool usable in a ticket or a chat thread.
 */
function syncHash() {
  const p = new URLSearchParams();
  p.set('view', state.view);
  if (state.path && state.path !== state.rootPath) p.set('path', state.path);
  if (state.window !== '-24h') p.set('window', state.window);
  if (state.metric !== 'apparent') p.set('metric', state.metric);
  // Travels in the link: a shared-scale listing is the thing worth pasting
  // into a ticket, and it does not read the same at the default.
  if (state.view === 'explorer' && state.sparkScale !== 'relative') {
    p.set('spark', state.sparkScale);
  }
  // Likewise: "the disk is filling" and "here is what moved this week" are
  // different claims, and a link should arrive making the one that was sent.
  if (state.view === 'overview' && state.usedScale !== 'fit') {
    p.set('used', state.usedScale);
  }
  if (state.view === 'compare') {
    // A comparison is the thing most worth sharing: "look at what happened
    // between these two moments" is the whole point of the view.
    const f = $('#diffFrom').value, t = $('#diffTo').value;
    if (f) p.set('from', f);
    if (t) p.set('to', t);
  }
  const h = '#' + p.toString();
  if (location.hash !== h) history.replaceState(null, '', h);
}

function readHash() {
  const p = new URLSearchParams(location.hash.slice(1));
  const v = p.get('view');
  if (v && ['overview', 'explorer', 'changes', 'compare', 'diagnostics'].includes(v)) state.view = v;
  if (p.get('path')) state.path = p.get('path');
  if (p.get('window')) state.window = p.get('window');
  if (p.get('metric')) state.metric = p.get('metric');
  if (['relative', 'absolute'].includes(p.get('spark'))) state.sparkScale = p.get('spark');
  if (['fit', 'fs'].includes(p.get('used'))) state.usedScale = p.get('used');
  state.diffFrom = p.get('from');
  state.diffTo = p.get('to');
}

function switchView(v) {
  // The diagnostics poll must not outlive its view, or every other page
  // quietly keeps hitting the server once a second forever.
  if (diagTimer) { clearTimeout(diagTimer); diagTimer = null; }
  state.view = v;
  $$('.tabs button').forEach((b) => b.classList.toggle('on', b.dataset.view === v));
  $$('.view').forEach((s) => s.classList.toggle('on', s.id === 'view-' + v));
  syncHash();
  // ECharts cannot size a hidden container, so resize once it is visible.
  requestAnimationFrame(() => Object.values(charts).forEach((c) => c.resize()));
  refresh();
}

function applyTheme(t) {
  document.documentElement.dataset.theme = t;
  localStorage.setItem('dutime-theme', t);
  // Re-read the custom properties and rebuild, rather than tinting: the dark
  // steps are their own validated set, not an automatic flip of the light ones.
  refresh();
}

async function init() {
  const saved = localStorage.getItem('dutime-theme');
  if (saved) document.documentElement.dataset.theme = saved;
  readHash();

  $('#theme').addEventListener('click', () => {
    const cur = document.documentElement.dataset.theme;
    const isDark = cur === 'dark'
      || (cur !== 'light' && matchMedia('(prefers-color-scheme: dark)').matches);
    applyTheme(isDark ? 'light' : 'dark');
  });

  $$('.tabs button').forEach((b) =>
    b.addEventListener('click', () => switchView(b.dataset.view)));

  $$('.seg [data-metric]').forEach((b) => b.addEventListener('click', () => {
    state.metric = b.dataset.metric;
    $$('.seg [data-metric]').forEach((x) => x.classList.toggle('on', x === b));
    refresh();
  }));

  $$('.seg [data-used]').forEach((b) => b.addEventListener('click', () => {
    state.usedScale = b.dataset.used;
    try { localStorage.setItem('dutime.usedScale', state.usedScale); } catch { /* private mode */ }
    $$('.seg [data-used]').forEach((x) => x.classList.toggle('on', x === b));
    // A drawing decision, not a different question for the server; the chart
    // is built in one pass, so redraw it. Only when it is on screen.
    if (state.view === 'overview') loadOverview();
    syncHash();
  }));

  $$('.seg [data-spark]').forEach((b) => b.addEventListener('click', () => {
    state.sparkScale = b.dataset.spark;
    try { localStorage.setItem('dutime.sparkScale', state.sparkScale); } catch { /* private mode */ }
    $$('.seg [data-spark]').forEach((x) => x.classList.toggle('on', x === b));
    // The scale is a drawing decision, not a different question for the
    // server — but the listing is built in one pass, so re-render it. Only
    // when it is on screen: the control lives inside the Explorer.
    if (state.view === 'explorer') loadListing();
    syncHash();
  }));

  $$('.seg [data-mode]').forEach((b) => b.addEventListener('click', () => {
    state.mode = b.dataset.mode;
    $$('.seg [data-mode]').forEach((x) => x.classList.toggle('on', x === b));
    $('#collapseWrap').style.visibility = state.mode === 'inclusive' ? 'visible' : 'hidden';
    refresh();
  }));
  $('#collapseWrap').style.visibility = 'hidden';

  $$('.seg [data-dir]').forEach((b) => b.addEventListener('click', () => {
    state.dir = b.dataset.dir;
    $$('.seg [data-dir]').forEach((x) => x.classList.toggle('on', x === b));
    refresh();
  }));

  $('#collapse').addEventListener('change', (e) => {
    state.collapse = e.target.checked;
    refresh();
  });

  $('#window').addEventListener('change', (e) => { state.window = e.target.value; refresh(); });
  $('#root').addEventListener('change', async (e) => {
    const name = e.target.selectedOptions[0]?.textContent || 'root';
    state.root = Number(e.target.value);
    state.path = null;
    // Clear, don't dim. Every pane below is showing another root's contents,
    // and a dimmed list of the wrong filenames still reads as a list of
    // filenames — the Explorer's panes finish at different times, so the
    // listing would otherwise sit there naming the previous root for however
    // long its own request takes.
    clearPanes(`Loading ${name}…`);
    $('#busyMsg').textContent = `Loading ${name}…`;
    await busy(async () => {
      await loadScans();
      await refresh();
    });
    $('#busyMsg').textContent = `${name} loaded.`;
  });

  $('#timeSlider').addEventListener('input', (e) => {
    state.scanIdx = Number(e.target.value);
    updateTimeLabel();
  });
  // Only the blocks. It used to also re-fetch the listing, with parameters
  // the slider does not appear in — a request per drag that could not change
  // anything on screen.
  $('#timeSlider').addEventListener('change', () => loadTreemap());

  $('#diffFrom').addEventListener('change', () => {
    syncDiffBounds();
    loadDiff();
    syncHash();
  });
  $('#diffTo').addEventListener('change', () => { loadDiff(); syncHash(); });

  $('#csv').addEventListener('click', () => {
    const rows = [['delta_bytes', 'path']].concat(
      state.lastChanges.map((r) => [r.delta, r.path.name]));
    const csv = rows.map((r) => r.map((c) => `"${String(c).replace(/"/g, '""')}"`).join(',')).join('\n');
    const a = document.createElement('a');
    a.href = URL.createObjectURL(new Blob([csv], { type: 'text/csv' }));
    a.download = 'dutime-changes.csv';
    a.click();
    URL.revokeObjectURL(a.href);
  });

  addEventListener('resize', () => Object.values(charts).forEach((c) => c.resize()));

  wireAuth();
  await refreshAuth();
  await boot();
  // Last, and unawaited by the panes: a status line is not worth delaying
  // the data for.
  loadStatus();
}

/* Load the root list and settle on one.
 *
 * Separate from init because signing in or out changes which roots exist as
 * far as this browser is concerned, and everything downstream — the picker,
 * the scan list, the time slider — has to be rebuilt from the new list
 * rather than left pointing at a root that is no longer visible.
 */
async function boot() {
  return busy(async () => {
  newLoad();
  try {
    const r = await api('roots');
    if (!r.roots.length) {
      document.querySelector('main').innerHTML = state.authed === false && !$('#signin').hidden
        ? '<div class="card"><div class="empty">Every tracked root is protected.<br><br>'
          + 'Sign in with the lock button above to view them.</div></div>'
        : '<div class="card"><div class="empty">No roots tracked yet.<br><br>'
          + 'Run <code>dutime scan /some/path</code> and reload.</div></div>';
      return;
    }
    $('#root').innerHTML = r.roots.map((x) =>
      `<option value="${x.root_id}">${escapeHtml(x.path.name)}</option>`).join('');
    // Stay where we are if that root is still visible; signing out of a
    // protected root has to land somewhere rather than erroring.
    const keep = r.roots.find((x) => x.root_id === state.root) || r.roots[0];
    // Only when moving off a root we were already on. On the first load
    // `state.root` is null, so an unguarded comparison discarded the path
    // that had just been read out of the permalink — every link naming a
    // directory opened at the root instead.
    if (state.root != null && keep.root_id !== state.root) state.path = null;
    state.root = keep.root_id;
    state.rootPath = keep.path.name;
    $('#root').value = state.root;
    await loadScans();
    state.scanIdx = Math.max(0, state.scans.length - 1);
    $('#timeSlider').value = state.scanIdx;
    updateTimeLabel();

    // Reflect anything the hash selected back into the controls.
    // A window from the hash that is not one of the presets would blank the
    // control; add it rather than showing an empty box.
    const wsel = $('#window');
    if (![...wsel.options].some((o) => o.value === state.window)) {
      wsel.add(new Option(`Last ${state.window.replace('-', '')}`, state.window));
    }
    wsel.value = state.window;
    $$('.seg [data-metric]').forEach((b) =>
      b.classList.toggle('on', b.dataset.metric === state.metric));
    $$('.seg [data-used]').forEach((b) =>
      b.classList.toggle('on', b.dataset.used === state.usedScale));
    $$('.seg [data-spark]').forEach((b) =>
      b.classList.toggle('on', b.dataset.spark === state.sparkScale));
    switchView(state.view);
  } catch (e) {
    toast(e.message);
  }
  });
}

init();
