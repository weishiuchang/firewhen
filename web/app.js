// firewhen web page (SPEC.md §10.4). Vanilla JS: no build step, no frameworks, no external
// resources. Live updates come from /api/stream; the page never polls.
//
// `api` below is the only code that talks to the server. It is exposed as `window.firewhenApi`
// (with `smoke()`, which calls every read endpoint) so the service's tests can exercise it.
'use strict';

(() => {
  // ─────────────────────────────── small helpers ───────────────────────────────

  const isObj = (x) => x !== null && typeof x === 'object' && !Array.isArray(x);
  const obj = (x) => (isObj(x) ? x : {});
  const arr = (x) => (Array.isArray(x) ? x : []);
  const num = (x) => (typeof x === 'number' && Number.isFinite(x) ? x : null);
  const str = (x) => (x === null || x === undefined ? '' : String(x));
  const NAME_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;
  const COPY = '\u0000copy'; // the Template menu's "copy of <name>": no example can have this name
  const KINDS = { trigger: 'trigger', triggers: 'trigger', rule: 'rule', rules: 'rule' };
  const STATUSES = ['running', 'ok', 'failed', 'skipped', 'dropped', 'cancelled', 'timed_out'];
  const LIVE_TYPES = ['fired', 'probe', 'run_started', 'run_finished', 'step', 'config_reloaded'];

  // ─────────────────────────────── API (all server access) ───────────────────────────────

  const api = (() => {
    class ApiError extends Error {
      constructor(status, body, message) {
        super(message);
        this.status = status; // 0 = the request never got a response
        this.body = body; // parsed JSON error body ({error, errors?, current_hash?}) or text
      }
    }

    async function request(method, path, opts = {}) {
      const headers = Object.assign({}, opts.headers);
      let body;
      if (opts.json !== undefined) {
        headers['Content-Type'] = 'application/json';
        body = JSON.stringify(opts.json);
      } else if (opts.yaml !== undefined) {
        headers['Content-Type'] = 'application/yaml';
        body = opts.yaml;
      }
      let res;
      try {
        res = await fetch(path, { method, headers, body, cache: 'no-store', credentials: 'same-origin' });
      } catch (e) {
        throw new ApiError(0, null, `cannot reach the service (${e.message})`);
      }
      const text = await res.text();
      let data = null;
      if (text) {
        try { data = JSON.parse(text); } catch { data = text; }
      }
      if (!res.ok) {
        const message = (isObj(data) && typeof data.error === 'string' && data.error)
          || (typeof data === 'string' && data.trim().slice(0, 300))
          || `HTTP ${res.status} ${res.statusText}`;
        if (res.status === 401) window.dispatchEvent(new CustomEvent('firewhen:unauthorized'));
        throw new ApiError(res.status, data, message);
      }
      return { status: res.status, data, etag: res.headers.get('ETag') };
    }

    function query(params) {
      const q = new URLSearchParams();
      for (const [k, v] of Object.entries(params || {})) {
        if (v !== undefined && v !== null && v !== '') q.set(k, String(v));
      }
      const s = q.toString();
      return s ? `?${s}` : '';
    }

    const dir = (kind) => (KINDS[kind] === 'rule' ? 'rules' : 'triggers');
    const one = (kind) => (KINDS[kind] === 'rule' ? 'rule' : 'trigger');
    const seg = encodeURIComponent;
    const quoted = (hash) => (hash ? `"${hash}"` : null);

    const self = {
      quoted,

      templates: async () => arr((await request('GET', '/api/templates')).data),
      status: async () => {
        const st = obj((await request('GET', '/api/status')).data);
        noteBuild(st);
        return st;
      },

      list: async () => {
        const d = obj((await request('GET', '/api/list')).data);
        return {
          triggers: arr(d.triggers), rules: arr(d.rules),
          trigger_status: arr(d.trigger_status), rule_status: arr(d.rule_status),
        };
      },

      // → {file: ObjectFile, etag: '"<hash>"' | null}
      get: async (kind, name) => {
        const r = await request('GET', `/api/${dir(kind)}/${seg(name)}`);
        const file = obj(r.data);
        return { file, etag: r.etag || quoted(obj(file.info).hash) };
      },

      // ifMatch: quoted hash or null (no If-Match: create or overwrite).
      // → {outcome: PutOutcome, etag, created}; throws ApiError 409 (body.current_hash) / 422 (body.errors).
      put: async (kind, name, text, ifMatch) => {
        const r = await request('PUT', `/api/${dir(kind)}/${seg(name)}`, {
          yaml: text, headers: ifMatch ? { 'If-Match': ifMatch } : {},
        });
        const outcome = obj(r.data);
        return {
          outcome, etag: r.etag || quoted(obj(outcome.info).hash),
          created: outcome.created === true || r.status === 201,
        };
      },

      remove: async (kind, name, ifMatch) => {
        await request('DELETE', `/api/${dir(kind)}/${seg(name)}`, { headers: ifMatch ? { 'If-Match': ifMatch } : {} });
      },

      // Sets the file's top-level `enabled:` line. → PutOutcome; throws ApiError 404 / 409 / 422
      // (body.errors).
      setEnabled: async (kind, name, enabled) => obj((await request('POST', `/api/${dir(kind)}/${seg(name)}/enabled`, {
        json: { enabled: enabled === true },
      })).data),

      // patch: {history_max_bytes?: '5GB' | bytes, paused?: bool, web?: bool,
      // failures?: '<trigger>' | null}, written to firewhen.yaml.
      // → DaemonStatus after the reload; throws ApiError 422 (body.errors) when invalid.
      settings: async (patch) => obj((await request('PATCH', '/api/settings', { json: patch })).data),

      // → {ok, errors: [], warnings: []}, whether the server answers 200 or 400/422.
      validate: async (kind, text) => {
        try {
          const d = obj((await request('POST', `/api/validate/${one(kind)}`, { yaml: text })).data);
          const errors = arr(d.errors);
          return { ok: d.ok !== false && errors.length === 0, errors, warnings: arr(d.warnings) };
        } catch (e) {
          if (e.status !== 400 && e.status !== 422) throw e;
          const b = obj(e.body);
          return { ok: false, errors: arr(b.errors).length ? arr(b.errors) : [e.message], warnings: arr(b.warnings) };
        }
      },

      test: async (rule, { event, execute } = {}) => {
        const body = { execute: execute === true };
        if (event !== undefined) body.event = event;
        return obj((await request('POST', `/api/rules/${seg(rule)}/test`, { json: body })).data);
      },

      emit: async (trigger, payload) =>
        obj((await request('POST', `/api/events/${seg(trigger)}`, { json: payload === undefined ? {} : payload })).data),

      // {rule, status, since, until, before, limit}
      runs: async (p) => arr((await request('GET', `/api/runs${query(p)}`)).data),
      run: async (id) => obj((await request('GET', `/api/runs/${seg(id)}`)).data),
      // {trigger, since, limit}
      events: async (p) => arr((await request('GET', `/api/events${query(p)}`)).data),
      probes: async (p) => arr((await request('GET', `/api/probes${query(p)}`)).data),
      // {rule, trigger, since, until}
      stats: async (p) => arr((await request('GET', `/api/stats${query(p)}`)).data),
      // {since, limit}; oldest first
      samples: async (p) => arr((await request('GET', `/api/samples${query(p)}`)).data),

      // Server-sent events. onEvent(type, data) per LiveEvent; onState(connected) on changes.
      // The browser reconnects by itself after a dropped connection; when it gives up (an HTTP
      // error), reconnect with backoff. Returns {close()}.
      stream(onEvent, onState) {
        let es = null;
        let timer = null;
        let closed = false;
        let backoff = 2000;
        const handle = (e) => {
          let d;
          try { d = JSON.parse(e.data); } catch { return; }
          const type = e.type && e.type !== 'message' ? e.type : obj(d).type;
          if (type) onEvent(type, obj(d));
        };
        const open = () => {
          timer = null;
          es = new EventSource('/api/stream');
          for (const t of LIVE_TYPES) es.addEventListener(t, handle);
          es.onmessage = handle; // unnamed events carry their type in the data
          es.onopen = () => { backoff = 2000; onState(true); };
          es.onerror = () => {
            onState(false);
            if (es.readyState === EventSource.CLOSED && !closed) {
              es = null;
              timer = setTimeout(open, backoff);
              backoff = Math.min(backoff * 2, 60000);
            }
          };
        };
        open();
        return {
          close() {
            closed = true;
            if (timer) clearTimeout(timer);
            if (es) es.close();
          },
        };
      },

      // Calls every read endpoint once; → {name: {ok, status?, error?, count?}}.
      async smoke() {
        const out = {};
        const check = async (name, fn) => {
          try {
            const v = await fn();
            out[name] = { ok: true, count: Array.isArray(v) ? v.length : undefined };
            return v;
          } catch (e) {
            out[name] = { ok: false, status: e.status, error: e.message };
            return null;
          }
        };
        await check('status', self.status);
        const ls = await check('list', self.list);
        await check('runs', () => self.runs({ limit: 5 }));
        await check('events', () => self.events({ limit: 5 }));
        await check('probes', () => self.probes({ limit: 5 }));
        await check('stats', () => self.stats({}));
        await check('samples', () => self.samples({ limit: 5 }));
        const t = ls && ls.triggers[0];
        const r = ls && ls.rules[0];
        if (t) await check('get_trigger', () => self.get('trigger', t.name));
        if (r) await check('get_rule', () => self.get('rule', r.name));
        return out;
      },
    };
    return self;
  })();
  window.firewhenApi = api;

  // ─────────────────────────────── DOM ───────────────────────────────

  function setAttrs(el, attrs) {
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v === null || v === undefined || v === false) continue;
      if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
      else if (k === 'value') el.value = v;
      else if (k === 'dataset') Object.assign(el.dataset, v);
      else el.setAttribute(k, v === true ? '' : String(v));
    }
  }

  // Replace an element's children; accepts nested arrays and skips null/false like h().
  function fill(el, ...kids) {
    el.replaceChildren();
    add(el, kids);
  }

  function add(el, kids) {
    for (const k of kids) {
      if (k === null || k === undefined || k === false || k === true || k === '') continue;
      if (Array.isArray(k)) add(el, k);
      else el.append(k instanceof Node ? k : String(k));
    }
  }

  function h(tag, attrs, ...kids) {
    const el = document.createElement(tag);
    setAttrs(el, attrs);
    add(el, kids);
    return el;
  }

  function svg(tag, attrs, ...kids) {
    const el = document.createElementNS('http://www.w3.org/2000/svg', tag);
    setAttrs(el, attrs);
    add(el, kids);
    return el;
  }

  const button = (label, onclick, cls, title) => h('button', { type: 'button', class: cls, onclick, title }, label);
  const dash = () => h('span', { class: 'muted' }, '–');
  const section = (title, ...content) => h('section', { class: 'sec' }, h('h2', null, title), ...content);
  // A section whose title has controls to its right.
  const sectionBar = (title, tools, ...content) => h('section', { class: 'sec' },
    h('div', { class: 'sec-head' }, h('h2', null, title), tools), ...content);
  const kv = (rows) => h('dl', { class: 'kv' }, rows.filter(Boolean).map(([k, v]) => [h('dt', null, k), h('dd', null, v)]));
  const pre = (text, cls) => h('pre', { class: cls || 'block' }, text);
  const editHref = (kind, name) => `#/edit/${kind}/${encodeURIComponent(name)}`;
  const runHref = (id) => `#/runs/${encodeURIComponent(id)}`;

  // headers: 'label', ['label', class] or a ready <th>.
  function table(headers, rows, empty, cls) {
    const th = (c) => (c instanceof Node ? c : typeof c === 'string' ? h('th', null, c) : h('th', { class: c[1] }, c[0]));
    const body = rows.length ? rows : [h('tr', null, h('td', { class: 'empty', colspan: headers.length }, empty || 'Nothing yet.'))];
    return h('table', { class: cls ? `grid ${cls}` : 'grid' }, h('thead', null, h('tr', null, headers.map(th))), h('tbody', null, body));
  }

  // A modal box; it lives outside the page, so live refreshes leave it alone. Removed when closed.
  function modal(label, ...content) {
    const dlg = h('dialog', { class: 'modal', 'aria-label': label }, ...content);
    dlg.addEventListener('close', () => dlg.remove());
    document.body.append(dlg);
    dlg.showModal();
    return dlg;
  }

  // ─────────────────────────────── formatting ───────────────────────────────

  const fmtClock = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit', second: '2-digit' });
  const fmtDay = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
  const fmtFull = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'medium' });

  const fmtUtcClock = new Intl.DateTimeFormat('en-GB', { timeZone: 'UTC', hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23' });

  // 16:09:49 UTC on the current UTC day, else 2026-11-25 16:09:49 UTC.
  function utcTime(ms) {
    const d = new Date(ms);
    const day = d.toISOString().slice(0, 10);
    return `${day === new Date().toISOString().slice(0, 10) ? '' : `${day} `}${fmtUtcClock.format(d)} UTC`;
  }

  function absTime(ms) {
    const d = new Date(ms);
    const now = new Date();
    if (d.toDateString() === now.toDateString()) return fmtClock.format(d);
    if (d.getFullYear() === now.getFullYear()) return fmtDay.format(d);
    return fmtFull.format(d);
  }

  function relTime(ms) {
    const diff = ms - Date.now();
    const a = Math.abs(diff);
    if (a < 5000) return 'now';
    let t;
    if (a < 60e3) t = `${Math.round(a / 1e3)} s`;
    else if (a < 3600e3) t = `${Math.round(a / 60e3)} min`;
    else if (a < 86400e3) {
      const hh = Math.floor(a / 3600e3);
      const mm = Math.round((a % 3600e3) / 60e3);
      t = hh < 10 && mm ? `${hh} h ${mm} min` : `${Math.round(a / 3600e3)} h`;
    } else {
      const dd = Math.floor(a / 86400e3);
      const hh = Math.round((a % 86400e3) / 3600e3);
      t = dd < 3 && hh ? `${dd} d ${hh} h` : `${Math.round(a / 86400e3)} d`;
    }
    return diff < 0 ? `${t} ago` : `in ${t}`;
  }

  // Local time plus a relative hint that the ticker keeps current.
  function when(ms) {
    if (num(ms) === null || ms <= 0) return dash();
    return h('span', { class: 'when', title: fmtFull.format(new Date(ms)) },
      absTime(ms), ' ', h('small', { dataset: { ts: String(ms) } }, relTime(ms)));
  }

  function fmtDur(ms) {
    ms = num(ms);
    if (ms === null) return '–';
    if (ms < 1000) return `${Math.round(ms)} ms`;
    const s = ms / 1000;
    if (s < 60) return `${Number(s.toFixed(s < 10 ? 2 : 1))} s`;
    const two = (big, bu, small, su) => (small ? `${big}${bu} ${small}${su}` : `${big}${bu}`);
    const m = Math.floor(s / 60);
    if (m < 60) return two(m, 'm', Math.floor(s % 60), 's');
    const hh = Math.floor(m / 60);
    if (hh < 24) return two(hh, 'h', m % 60, 'm');
    return two(Math.floor(hh / 24), 'd', hh % 24, 'h');
  }

  function fmtBytes(b) {
    b = num(b);
    if (b === null) return '–';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let i = 0;
    while (b >= 1024 && i < units.length - 1) { b /= 1024; i++; }
    return `${i === 0 ? b : b.toFixed(b < 10 ? 2 : b < 100 ? 1 : 0)} ${units[i]}`;
  }

  // Bytes in the service's size syntax (powers of 1024), exactly: 5GB, 1536MB, or plain bytes.
  function sizeText(b) {
    b = num(b);
    if (b === null || b < 0) return '';
    for (const [u, size] of [['TB', 2 ** 40], ['GB', 2 ** 30], ['MB', 2 ** 20], ['KB', 2 ** 10]]) {
      if (b >= size && b % size === 0) return `${b / size}${u}`;
    }
    return String(b);
  }

  const fmtNum = (n) => (num(n) === null ? '–' : n.toLocaleString());
  const shortHash = (s) => (s ? String(s).slice(0, 10) : '–');

  function jsonText(v, space) {
    try {
      const t = JSON.stringify(v, null, space);
      return t === undefined ? String(v) : t;
    } catch {
      return String(v);
    }
  }

  function oneLine(v, max) {
    const t = (typeof v === 'string' ? v : jsonText(v)).replace(/\s+/g, ' ').trim();
    return t.length > max ? `${t.slice(0, max - 1)}…` : t;
  }

  const clip = (t, max = 4000) => (t.length > max ? `${t.slice(0, max)}…` : t);
  const utf8 = new TextEncoder();

  // A JSON value on one line; the full value in the tooltip.
  function valueEl(v, max = 60) {
    if (v === null || v === undefined) return dash();
    const full = typeof v === 'string' ? v : jsonText(v, 2);
    return h('code', { class: 'val', title: clip(full) }, oneLine(v, max) || '""');
  }

  const badge = (text, cls) => h('span', { class: `badge ${cls || ''}` }, text);
  const statusBadge = (s) => (s ? badge(String(s).replace('_', ' '), `s-${s}`) : dash());

  function argvText(argv) {
    return arr(argv).map((a) => (/^[\w@%+=:,./-]+$/.test(str(a)) ? str(a) : JSON.stringify(str(a)))).join(' ');
  }

  function pairs(x) {
    if (isObj(x)) return Object.entries(x);
    return arr(x).map((p) => (Array.isArray(p) ? [str(p[0]), str(p[1])] : [jsonText(p), '']));
  }

  // ─────────────────────────────── messages ───────────────────────────────

  function msg(kind, title, lines, ...extra) {
    const items = arr(lines).filter((l) => l !== null && l !== undefined && l !== '');
    return h('div', { class: `msg ${kind}` },
      h('div', { class: 'msg-title' }, title),
      items.length ? h('ul', null, items.map((l) => h('li', null, typeof l === 'string' ? l : jsonText(l)))) : null,
      ...extra);
  }

  function errorBox(e) {
    const status = e && e.status ? ` (HTTP ${e.status})` : '';
    const lines = arr(obj(e && e.body).errors);
    return msg('bad', `${(e && e.message) || String(e)}${status}`, lines);
  }

  const toasts = document.getElementById('toasts');
  function flash(text, kind = 'info', details) {
    const items = arr(details);
    const el = h('div', { class: `toast ${kind}` },
      h('button', { type: 'button', class: 'x', title: 'Dismiss', onclick: () => el.remove() }, '×'),
      h('div', null, text),
      items.length ? h('ul', null, items.map((d) => h('li', null, d))) : null);
    toasts.append(el);
    if (!items.length && kind !== 'bad') setTimeout(() => el.remove(), 5000);
  }

  const banner = document.getElementById('banner');
  window.addEventListener('firewhen:unauthorized', () => {
    if (!banner.hidden) return;
    const input = h('input', { type: 'password', placeholder: 'FIREWHEN_TOKEN', autocomplete: 'off' });
    const signIn = () => { if (input.value) location.href = `/login?token=${encodeURIComponent(input.value)}`; };
    input.addEventListener('keydown', (e) => { if (e.key === 'Enter') signIn(); });
    fill(banner,
      h('span', null, 'This service needs its token (FIREWHEN_TOKEN). Signing in sets a cookie in this browser. '),
      input, ' ', button('Sign in', signIn, 'primary'));
    banner.hidden = false;
  });

  window.addEventListener('error', (e) => flash(`Page error: ${e.message}`, 'bad'));
  window.addEventListener('unhandledrejection', (e) => flash(`Page error: ${(e.reason && e.reason.message) || e.reason}`, 'bad'));

  // ─────────────────────────────── refresh scheduling ───────────────────────────────

  // Refreshes run when something changed (a live event), at most once per `gap` ms, never
  // concurrently, and not while the tab is hidden (deferred until it is shown again).
  const deferred = new Set();
  function refresher(fn, gap) {
    let timer = null;
    let last = 0;
    let running = false;
    let again = false;
    let dead = false;
    async function run() {
      timer = null;
      if (dead) return;
      if (document.hidden) { deferred.add(trigger); return; }
      running = true;
      last = Date.now();
      try { await fn(); } catch (e) { if (!dead) flash(e.message || String(e), 'bad'); }
      running = false;
      if (again) { again = false; trigger(); }
    }
    function trigger() {
      if (dead) return;
      if (running) { again = true; return; }
      if (!timer) timer = setTimeout(run, Math.max(0, last + gap - Date.now()));
    }
    trigger.now = () => {
      if (timer) clearTimeout(timer);
      timer = null;
      last = 0;
      trigger();
    };
    trigger.cancel = () => {
      dead = true;
      if (timer) clearTimeout(timer);
      deferred.delete(trigger);
    };
    return trigger;
  }

  function tick() {
    for (const el of document.querySelectorAll('[data-ts]')) el.textContent = relTime(Number(el.dataset.ts));
  }
  setInterval(() => { if (!document.hidden) tick(); }, 10000);

  document.addEventListener('visibilitychange', () => {
    if (document.hidden) return;
    tick();
    const fns = [...deferred];
    deferred.clear();
    for (const f of fns) f();
  });

  // ─────────────────────────────── shared pieces ───────────────────────────────

  // paused: the emergency stop as of the latest status (true, false or null = not known yet).
  const app = { listing: null, paused: null };

  // Builds (DaemonStatus.build): loaded = the first one seen, taken as the build this page came
  // from; now = the latest. Every status read notes it.
  const build = { loaded: null, now: null };
  function noteBuild(st) {
    const b = str(st.build);
    if (!b || b === build.now) return;
    if (!build.loaded) build.loaded = b;
    build.now = b;
    renderLive();
  }

  async function listing() {
    if (!app.listing) app.listing = await api.list();
    return app.listing;
  }

  function byName(list) {
    const m = new Map();
    for (const x of arr(list)) if (isObj(x) && x.name) m.set(x.name, x);
    return m;
  }

  // ─────────────────────────────── trigger types ───────────────────────────────

  // TriggerStatus.source / Template.source → name, what wakes it, and a 16×16 stroke icon.
  const TRIGGER_TYPES = {
    every: { label: 'Every', what: 'a fixed interval', d: 'M13 8a5 5 0 1 1-1.46-3.54M13 2.5V5h-2.5' },
    cron: { label: 'Cron', what: 'a schedule', d: 'M8 2.5a5.5 5.5 0 1 0 0 11a5.5 5.5 0 1 0 0-11M8 5v3l2 1.5' },
    at: { label: 'At', what: 'once, at a set time', d: 'M3 4h10v9.5H3zM3 7h10M5.5 2.5v3M10.5 2.5v3M7.5 10h1' },
    file: { label: 'File', what: 'changes under a path', d: 'M4 1.5h5l3 3v10H4zM9 1.5v3h3' },
    stream: { label: 'Stream', what: 'each line a command prints', d: 'M2.5 4l3 3-3 3M7.5 12h6' },
    event: { label: 'Event-only', what: 'woken by emit', d: 'M9 1.5L4 9h4l-1 5.5 5-7.5H8z' },
  };
  const typeText = (source) => { const t = TRIGGER_TYPES[source]; return t ? `${t.label}: ${t.what}` : ''; };

  // The type icon shown before a trigger's name. Drawn by the page only: not part of the name
  // (nor copied with it) and never written to a file.
  function typeIcon(source) {
    const t = TRIGGER_TYPES[source];
    if (!t) return null;
    return svg('svg', { class: 'ticon', viewBox: '0 0 16 16', width: 14, height: 14, role: 'img', 'aria-label': typeText(source) },
      svg('title', null, typeText(source)),
      svg('path', { d: t.d, fill: 'none', stroke: 'currentColor', 'stroke-width': 1.4, 'stroke-linecap': 'round', 'stroke-linejoin': 'round' }));
  }

  // A trigger's type from the latest listing ('' when unknown: not loaded, or no such trigger).
  const sourceMaps = new WeakMap();
  function sourceOf(name) {
    const ls = app.listing;
    if (!ls) return '';
    let m = sourceMaps.get(ls);
    if (!m) {
      m = new Map(arr(ls.trigger_status).filter(isObj).map((s) => [s.name, str(s.source)]));
      sourceMaps.set(ls, m);
    }
    return m.get(name) || '';
  }

  // A link to a trigger, its type icon first.
  const triggerLink = (name) => h('a', { href: editHref('trigger', name) }, typeIcon(sourceOf(name)), name);

  // An object's state as [text, badge class, note?]; running undefined = not known.
  function stateItems(info, running, label = 'running') {
    const i = obj(info);
    const out = [];
    if (i.enabled === false) out.push(['disabled', 's-skipped']);
    if (i.valid === false) out.push(['invalid', 's-failed', i.running_hash ? 'last valid version runs' : 'not running']);
    else if (i.enabled !== false && running !== undefined) out.push(running ? [label, 's-ok'] : ['stopped', 's-skipped']);
    return out;
  }

  const objectState = (info, running, label) => stateItems(info, running, label).map(([text, cls, note]) =>
    [badge(text, cls), note ? h('span', { class: 'muted small' }, ` ${note}`) : null]);

  // The same as text, for sorting; null when there is no state to show.
  const stateLabel = (info, running, label) =>
    stateItems(info, running, label).map(([text, , note]) => (note ? `${text} ${note}` : text)).join(' ') || null;

  function dbBar(store) {
    const s = obj(store);
    const max = num(s.max_bytes) || 0;
    const used = num(s.used_bytes) ?? num(s.db_bytes) ?? 0;
    const pct = max ? Math.min(100, (used / max) * 100) : 0;
    const level = h('div', { class: `fill ${pct >= 90 ? 'bad' : pct >= 80 ? 'warn' : ''}` });
    level.style.width = `${pct}%`;
    const mark = h('div', { class: 'mark', title: 'trimming starts at 90 % of the cap' });
    return h('div', { class: 'dbbar' },
      h('div', { class: 'bar' }, level, mark),
      h('div', { class: 'small' },
        `${fmtBytes(used)} used of ${max ? fmtBytes(max) : '–'}`,
        max ? ` (${pct.toFixed(pct < 1 ? 2 : 1)} %)` : '',
        num(s.db_bytes) !== null ? h('span', { class: 'muted' }, ` · file ${fmtBytes(s.db_bytes)}`) : null));
  }

  // ─────────────────────────────── emitting ───────────────────────────────

  // TriggerStatus.data_used: what the trigger's rules read of event.data (true = all of it, an
  // object = these fields, nested where they read nested fields; absent = nothing).
  const usesData = (used) => used === true || (isObj(used) && Object.keys(used).length > 0);

  // Dotted paths of the fields the rules read: {service: true, meta: {by: true}} → service, meta.by.
  function dataPaths(used, prefix = '') {
    if (!isObj(used)) return [];
    return Object.entries(used).flatMap(([k, v]) => (isObj(v) ? dataPaths(v, `${prefix}${k}.`) : [`${prefix}${k}`]));
  }

  // Wake data a trigger's own source fills in (TriggerStatus.source; SPEC.md §4.2.1). A manual
  // emit replaces it, so the payload must carry what the rules read; these are typed samples.
  const scheduled = { scheduled_ms: () => Date.now() };
  const SOURCE_DATA = {
    every: scheduled,
    cron: scheduled,
    at: scheduled,
    file: { paths: () => [''] },
    stream: { line: () => '' },
  };

  // A starting payload: each field the rules read, as its source's sample or "" (all of it
  // read: {}).
  function dataSkeleton(used, source) {
    if (!isObj(used)) return {};
    const samples = SOURCE_DATA[source] || {};
    return Object.fromEntries(Object.entries(used).map(([k, v]) =>
      [k, isObj(v) ? dataSkeleton(v) : samples[k] ? samples[k]() : '']));
  }

  const skeletonText = (used, source) => JSON.stringify(dataSkeleton(used, source), null, 2);

  // One line saying what the payload is for.
  function dataHint(used) {
    if (used === true) return 'Its rules read all of event.data, so they may need fields; this JSON becomes the event data.';
    const paths = dataPaths(used);
    if (!paths.length) return 'Its rules read no event data; this JSON becomes wake.data (and the event data when it fires).';
    return ['Its rules read ', paths.map((f, k) => [k ? ', ' : '', h('code', null, f)]),
      ' of event.data, so a manual emit must give them; this JSON becomes the event data.'];
  }

  // Put the cursor inside the first empty string of a skeleton, ready to type the first value.
  function caretToFirstBlank(box) {
    const i = box.value.indexOf('""');
    box.focus();
    if (i >= 0) box.setSelectionRange(i + 1, i + 1);
  }

  // Emit to a trigger and report the outcome as a notice.
  async function emitTrigger(name, payload) {
    const r = await api.emit(name, payload);
    if (r.fired) flash([`${name}: fired event ${str(r.event_id)}. `, h('a', { href: '#/runs' }, 'Runs')], 'ok');
    else flash(`${name}: ${r.note || 'not fired: the trigger did not fire for this wake'}`, 'info');
    return r;
  }

  // The payload box (a modal).
  function emitDialog(name, used, source) {
    const box = h('textarea', { class: 'json', spellcheck: 'false', rows: 8, 'aria-label': 'Event data (JSON)' });
    box.value = skeletonText(used, source);
    const result = h('div');
    let sending = false;
    async function send() {
      if (sending) return;
      let payload = {};
      if (box.value.trim()) {
        try {
          payload = JSON.parse(box.value);
        } catch (e) {
          fill(result, msg('bad', 'The data is not valid JSON.', [e.message]));
          return;
        }
      }
      sending = true;
      bSend.disabled = true;
      try {
        await emitTrigger(name, payload);
        dlg.close();
      } catch (e) {
        fill(result, errorBox(e));
      } finally {
        sending = false;
        bSend.disabled = false;
      }
    }
    const bSend = button('Emit', () => send(), 'primary', 'Emit (⌘/Ctrl+Enter)');
    box.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) { e.preventDefault(); send(); }
    });
    const dlg = modal(`Emit ${name}`,
      h('h2', null, 'Emit ', h('code', null, name)),
      h('p', { class: 'muted small' }, dataHint(used)),
      box, result,
      h('div', { class: 'row' }, bSend, button('Cancel', () => dlg.close())));
    caretToFirstBlank(box);
  }

  // The Emit button of a trigger: straight away when its rules read no event data, else via the
  // payload box.
  function emitButton(name, status, info) {
    const used = status.data_used;
    const off = app.paused === true ? 'firewhen is paused: resume it to emit'
      : info.enabled === false ? 'The trigger is disabled'
      : typeof status.running !== 'boolean' ? 'The trigger is not loaded (see its config error)' : null;
    const b = button(usesData(used) ? 'Emit…' : 'Emit', async () => {
      if (usesData(used)) { emitDialog(name, used, status.source); return; }
      b.disabled = true;
      try { await emitTrigger(name, {}); } catch (e) { flash(`${name}: ${e.message || e}`, 'bad'); } finally { b.disabled = false; }
    }, 'small', off || (usesData(used) ? `Wake ${name} now, with event data` : `Wake ${name} now`));
    b.disabled = Boolean(off);
    b.dataset.key = `emit:${name}`;
    return b;
  }

  // ─────────────────────────────── overview ───────────────────────────────

  // Sort keys: null = missing (last in either direction); numbers (times, counts) numerically and
  // before text; text alphabetically, digit runs by value.
  const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });
  const missing = (k) => k === null || k === undefined || (typeof k === 'number' && !Number.isFinite(k));
  const timeKey = (ms) => (num(ms) !== null && ms > 0 ? ms : null);
  const valueKey = (v) => (v === null || v === undefined ? null
    : typeof v === 'number' || typeof v === 'string' ? v : jsonText(v));

  function compareKeys(a, b) {
    if (typeof a === 'number' && typeof b === 'number') return a - b;
    if (typeof a === 'number' || typeof b === 'number') return typeof a === 'number' ? -1 : 1;
    return collator.compare(String(a), String(b));
  }

  // Rows sorted by key(row): dir 1 ascending, -1 descending; missing keys last; ties by name.
  function sortRows(rows, key, dir) {
    return rows.map((r) => [r, key(r)]).sort(([ra, a], [rb, b]) => {
      const ma = missing(a);
      const mb = missing(b);
      if (ma !== mb) return ma ? 1 : -1;
      return (ma ? 0 : compareKeys(a, b) * dir) || collator.compare(ra.name, rb.name);
    }).map(([r]) => r);
  }

  // Live re-renders replace the controls; keyboard focus moves to the new one with the same data-key.
  function focusKey(root) {
    const a = document.activeElement;
    return a && a !== document.body && root.contains(a) && a.dataset ? a.dataset.key || null : null;
  }

  function restoreFocus(root, key) {
    if (!key) return;
    const next = [...root.querySelectorAll('[data-key]')].find((x) => x.dataset.key === key);
    if (next && !next.disabled) next.focus({ preventScroll: true });
  }

  // An 8-tooth gear round a hole, in a 16×16 box.
  const GEAR_PATH = (() => {
    const c = 8;
    const w = Math.PI / 8;
    const pt = (r, a) => `${(c + r * Math.cos(a)).toFixed(2)},${(c + r * Math.sin(a)).toFixed(2)}`;
    let d = '';
    for (let k = 0; k < 8; k++) {
      const a = k * 2 * w;
      d += `${k ? 'L' : 'M'}${pt(5.5, a - 0.5 * w)}L${pt(7.6, a - 0.3 * w)}L${pt(7.6, a + 0.3 * w)}L${pt(5.5, a + 0.5 * w)}`;
    }
    return `${d}ZM${c + 2.3},${c}a2.3,2.3 0 1 0 -4.6,0a2.3,2.3 0 1 0 4.6,0Z`;
  })();
  const gearIcon = () => svg('svg', { viewBox: '0 0 16 16', width: 13, height: 13, 'aria-hidden': 'true' },
    svg('path', { d: GEAR_PATH, fill: 'currentColor', 'fill-rule': 'evenodd' }));

  const plural = (n, word) => `${fmtNum(n)} ${word}${n === 1 ? '' : 's'}`;

  // An API error on one line: its message, HTTP status and the server's list of errors.
  function errorLine(e) {
    const errors = arr(obj(e && e.body).errors).map((x) => (typeof x === 'string' ? x : jsonText(x)));
    return `${(e && e.message) || String(e)}${e && e.status ? ` (HTTP ${e.status})` : ''}${errors.length ? `: ${errors.join('; ')}` : ''}`;
  }

  function overviewView() {
    const cards = h('div', { class: 'cards' });
    const meta = h('div', { class: 'meta muted small' });
    const body = h('div', null, h('p', { class: 'muted' }, 'Loading…'));
    const el = h('div', { class: 'view' },
      h('div', { class: 'toolbar' }, h('h1', null, 'Overview'), h('span', { class: 'spacer' }),
        h('a', { class: 'btn', href: '#/new/trigger' }, 'New trigger'),
        h('a', { class: 'btn', href: '#/new/rule' }, 'New rule')),
      cards, meta, body);

    // Per table: the selection and the sort outlive live re-renders; busy while a bulk action
    // runs; order = the names as shown; ui = the current render's controls.
    const tables = {};
    for (const kind of ['trigger', 'rule']) {
      tables[kind] = { sel: new Set(), sort: { key: 'name', dir: 1 }, busy: false, order: [], ui: null };
    }
    let last = null; // {st, ls} of the latest refresh

    const card = (label, value, sub, cls) =>
      h('div', { class: `card ${cls || ''}` }, h('div', { class: 'label' }, label), h('div', { class: 'value' }, value),
        sub ? h('div', { class: 'sub muted' }, sub) : null);

    function renderStatus(st) {
      const store = obj(st.store);
      const dropped = num(store.dropped_records) ?? 0;
      const errors = num(st.config_errors) ?? 0;
      const started = num(st.started_ms);
      const gear = h('button', {
        type: 'button', class: 'icon', title: 'Change the history cap', 'aria-label': 'Change the history cap',
        'data-key': 'cap', onclick: () => capDialog(store),
      }, gearIcon());
      fill(cards,
        card('Triggered', fmtNum(st.fired), started ? `since ${utcTime(started)}` : null),
        card('CPU time', fmtDur(st.cpu_ms), 'user + system'),
        card('Memory', fmtBytes(st.rss_bytes), 'resident'),
        card(['Database', gear], dbBar(store), null, 'wide'),
        card('Dropped records', fmtNum(dropped), 'history queue full', dropped > 0 ? 'warn' : ''),
        card('Config errors', fmtNum(errors), errors > 0 ? 'see the tables below' : null, errors > 0 ? 'bad' : ''),
        card('History', plural(store.runs, 'run'), `${plural(store.events, 'event')} · ${plural(store.probes, 'probe')}`));
      fill(meta,
        [['config', st.config_dir], ['data', st.data_dir], ['listen', st.listen], ['file watch', st.file_watch]]
          .filter(([, v]) => v).map(([k, v], i) => [i ? ' · ' : '', `${k} `, h('code', null, v)]));
    }

    // ── selection and bulk actions ──

    // Bring the current render's checkboxes, row highlights and bulk buttons in line with the selection.
    function sync(kind) {
      const t = tables[kind];
      const u = t.ui;
      if (!u) return;
      let n = 0;
      for (const [name, { pick, tr }] of u.picks) {
        const on = t.sel.has(name);
        pick.checked = on;
        tr.classList.toggle('sel', on);
        if (on) n++;
      }
      u.all.checked = n > 0 && n === u.picks.size;
      u.all.indeterminate = n > 0 && n < u.picks.size;
      for (const b of u.buttons) b.disabled = t.busy || n === 0;
      u.count.textContent = n ? `${n} selected` : '';
    }

    function bulkTools(kind) {
      const what = `the selected ${kind}s`;
      const buttons = [
        button('Disable', () => bulk(kind, 'disable'), 'small', `Disable ${what} (sets enabled: false in each file)`),
        button('Enable', () => bulk(kind, 'enable'), 'small', `Enable ${what}`),
        button('Delete…', () => bulk(kind, 'delete'), 'small danger', `Delete the files of ${what}`),
      ];
      buttons.forEach((b, k) => { b.dataset.key = `bulk:${kind}:${k}`; });
      const count = h('span', { class: 'muted small' });
      return { el: h('div', { class: 'bulk' }, buttons, count), buttons, count };
    }

    function bulk(kind, verb) {
      const t = tables[kind];
      const names = t.order.filter((n) => t.sel.has(n));
      if (!names.length || t.busy) return;
      if (verb === 'delete') confirmDelete(kind, names);
      else runBulk(kind, verb, names);
    }

    function confirmDelete(kind, names) {
      const infos = byName(obj(last && last.ls)[`${kind}s`]);
      const n = names.length;
      const bDelete = button(`Delete ${plural(n, kind)}`, () => { dlg.close(); runBulk(kind, 'delete', names); }, 'danger');
      const bCancel = button('Cancel', () => dlg.close());
      bCancel.autofocus = true;
      const dlg = modal(`Delete ${plural(n, kind)}`,
        h('h2', null, `Delete ${plural(n, kind)}?`),
        h('p', null, `This deletes ${n === 1 ? 'this file' : 'these files'}${kind === 'trigger' ? ` and stops ${n === 1 ? 'the trigger' : 'the triggers'}` : ''}. It can’t be undone.`),
        h('ul', { class: 'files' }, names.map((x) => {
          const path = str(obj(infos.get(x)).path);
          return h('li', null, path ? h('code', null, path) : [h('code', null, x), h('span', { class: 'muted' }, ' (no file listed)')]);
        })),
        h('div', { class: 'row' }, bDelete, bCancel));
    }

    // One call per name, one after another, then one notice. Done names leave the selection.
    async function runBulk(kind, verb, names) {
      const t = tables[kind];
      const infos = byName(obj(last && last.ls)[`${kind}s`]); // hashes for If-Match on delete
      t.busy = true;
      sync(kind);
      let done = 0;
      const fails = [];
      const warnings = [];
      for (const n of names) {
        try {
          if (verb === 'delete') {
            await api.remove(kind, n, api.quoted(obj(infos.get(n)).hash));
          } else {
            const out = await api.setEnabled(kind, n, verb === 'enable');
            for (const w of arr(out.warnings)) warnings.push(`${n}: warning: ${w}`);
          }
          done++;
          t.sel.delete(n);
        } catch (e) {
          fails.push(`${n}: ${errorLine(e)}`);
        }
      }
      t.busy = false;
      app.listing = null;
      const past = { disable: 'Disabled', enable: 'Enabled', delete: 'Deleted' }[verb];
      if (fails.length) flash(`${past} ${fmtNum(done)} of ${plural(names.length, kind)}; ${fmtNum(fails.length)} failed.`, 'bad', [...fails, ...warnings]);
      else flash(`${past} ${plural(done, kind)}.`, 'ok', warnings);
      sync(kind);
      refresh();
    }

    // ── tables ──

    function sortHead(kind, c) {
      const s = tables[kind].sort;
      const on = s.key === c.key;
      return h('th', { class: c.cls, 'aria-sort': on ? (s.dir > 0 ? 'ascending' : 'descending') : null },
        h('button', {
          type: 'button', class: on ? 'sort on' : 'sort', 'data-key': `sort:${kind}:${c.key}`,
          title: on ? 'Click to reverse the order' : `Sort by ${c.label.toLowerCase()}`,
          onclick: () => {
            tables[kind].sort = { key: c.key, dir: on ? -s.dir : 1 };
            render();
          },
        }, c.label, h('span', { class: 'arrow', 'aria-hidden': 'true' }, on && s.dir < 0 ? '▼' : '▲')));
    }

    // A checkbox column, then cols ({key, label, cls?, sort?(row), cell(row)}); rows {name, err?},
    // sorted as chosen, each error row under its row.
    function objectTable(kind, rows, cols, empty) {
      const t = tables[kind];
      const names = new Set(rows.map((r) => r.name));
      for (const n of t.sel) if (!names.has(n)) t.sel.delete(n);
      const col = cols.find((c) => c.sort && c.key === t.sort.key) || cols[0];
      const sorted = sortRows(rows, col.sort, t.sort.dir);
      t.order = sorted.map((r) => r.name);

      const all = h('input', {
        type: 'checkbox', class: 'pick', 'aria-label': `Select all ${kind}s`, 'data-key': `all:${kind}`, disabled: !rows.length,
      });
      all.addEventListener('change', () => {
        if (all.checked) for (const n of t.order) t.sel.add(n);
        else t.sel.clear();
        sync(kind);
      });
      const picks = new Map();
      const trs = sorted.flatMap((r) => {
        const pick = h('input', { type: 'checkbox', class: 'pick', 'aria-label': `Select ${r.name}`, 'data-key': `pick:${kind}:${r.name}` });
        pick.addEventListener('change', () => {
          if (pick.checked) t.sel.add(r.name);
          else t.sel.delete(r.name);
          sync(kind);
        });
        const tr = h('tr', null, h('td', { class: 'pick' }, pick), cols.map((c) => c.cell(r)));
        picks.set(r.name, { pick, tr });
        return r.err ? [tr, h('tr', { class: 'errrow' }, h('td', { colspan: cols.length + 1 }, r.err))] : [tr];
      });

      const tools = bulkTools(kind);
      t.ui = { all, picks, buttons: tools.buttons, count: tools.count };
      sync(kind);
      const heads = [h('th', { class: 'pick' }, all), ...cols.map((c) => (c.sort ? sortHead(kind, c) : h('th', { class: c.cls }, c.label)))];
      return sectionBar(`${kind === 'rule' ? 'Rules' : 'Triggers'} (${rows.length})`, tools.el, table(heads, trs, empty, 'ov'));
    }

    const nameCell = (kind, r) => h('td', null,
      h('a', { href: editHref(kind, r.name) }, kind === 'trigger' ? typeIcon(str(r.s.source)) : null, r.name),
      r.i.description ? h('div', { class: 'desc', title: r.i.description }, r.i.description) : null);

    function triggersTable(ls) {
      const infos = byName(ls.triggers);
      const status = byName(ls.trigger_status);
      const rows = [...new Set([...infos.keys(), ...status.keys()])].map((name) => {
        const i = obj(infos.get(name));
        const s = obj(status.get(name));
        const errs = [i.error && ['config: ', i.error], s.error && ['runtime: ', s.error]].filter(Boolean);
        return {
          name, i, s, running: typeof s.running === 'boolean' ? s.running : undefined,
          err: errs.length ? errs.map((e) => h('div', { class: 'err' }, e)) : null,
        };
      });
      const cols = [
        { key: 'name', label: 'Trigger', sort: (r) => r.name, cell: (r) => nameCell('trigger', r) },
        { key: 'wake', label: 'Wake', sort: (r) => (r.s.wake ? str(r.s.wake) : null),
          cell: (r) => h('td', null, r.s.wake ? h('code', null, r.s.wake) : dash()) },
        { key: 'next', label: 'Next wake', sort: (r) => timeKey(r.s.next_ms),
          cell: (r) => h('td', null, r.s.next_ms ? when(r.s.next_ms) : dash()) },
        { key: 'value', label: 'Value', sort: (r) => valueKey(r.s.value), cell: (r) => h('td', { class: 'valcell' }, valueEl(r.s.value)) },
        { key: 'fired', label: 'Last fired', sort: (r) => timeKey(r.s.last_fired_ms), cell: (r) => h('td', null, when(r.s.last_fired_ms)) },
        { key: 'state', label: 'State', sort: (r) => stateLabel(r.i, r.running),
          cell: (r) => h('td', { class: 'state' }, objectState(r.i, r.running)) },
        { key: 'emit', label: '', cls: 'act', cell: (r) => h('td', { class: 'act' }, emitButton(r.name, r.s, r.i)) },
      ];
      return objectTable('trigger', rows, cols, ['No triggers yet. ', h('a', { href: '#/new/trigger' }, 'Create one')]);
    }

    function rulesTable(ls) {
      const infos = byName(ls.rules);
      const status = byName(ls.rule_status);
      const triggers = byName(ls.triggers);
      const now = Date.now();
      const rows = [...new Set([...infos.keys(), ...status.keys()])].map((name) => {
        const i = obj(infos.get(name));
        const s = obj(status.get(name));
        const cool = num(s.cooldown_until_ms);
        return {
          name, i, s, running: status.has(name) ? true : undefined, cool: cool && cool > now ? cool : null,
          err: i.error ? h('div', { class: 'err' }, 'config: ', i.error) : null,
        };
      });
      const cols = [
        { key: 'name', label: 'Rule', sort: (r) => r.name, cell: (r) => nameCell('rule', r) },
        { key: 'on', label: 'On', sort: (r) => arr(r.s.on).map(str).join(', ') || null,
          cell: (r) => h('td', null, arr(r.s.on).length
            ? arr(r.s.on).map((t, k) => [k ? ', ' : '', triggers.has(t)
              ? triggerLink(t)
              : h('span', { class: 'muted', title: 'no trigger with this name' }, `${t}?`)])
            : dash()) },
        { key: 'last', label: 'Last run', sort: (r) => timeKey(r.s.last_run_ms),
          cell: (r) => h('td', null, r.s.last_run_ms ? [when(r.s.last_run_ms), ' ',
            h('a', { href: `#/runs?rule=${encodeURIComponent(r.name)}` }, statusBadge(r.s.last_status))] : dash()) },
        { key: 'active', label: 'Active', cls: 'num', sort: (r) => num(r.s.active_runs) ?? 0,
          cell: (r) => h('td', { class: 'num' }, fmtNum(r.s.active_runs ?? 0)) },
        { key: 'queued', label: 'Queued', cls: 'num', sort: (r) => num(r.s.queued) ?? 0,
          cell: (r) => h('td', { class: 'num' }, fmtNum(r.s.queued ?? 0)) },
        { key: 'cooldown', label: 'Cooldown until', sort: (r) => r.cool, cell: (r) => h('td', null, r.cool ? when(r.cool) : dash()) },
        { key: 'state', label: 'State', sort: (r) => stateLabel(r.i, r.running, 'active'),
          cell: (r) => h('td', { class: 'state' }, objectState(r.i, r.running, 'active')) },
      ];
      return objectTable('rule', rows, cols, ['No rules yet. ', h('a', { href: '#/new/rule' }, 'Create one')]);
    }

    function mcpTable(st) {
      const servers = arr(st.mcp_servers).filter(isObj);
      if (!servers.length) return null;
      // A session opens on the first call and closes after 5 minutes without one.
      const session = (m) => m.connected ? badge('open', 's-ok') : m.error ? badge('failed', 's-failed') : badge('closed', 's-skipped');
      return section('MCP servers', table(['Server', 'URL', 'Session', 'Error'], servers.map((m) => h('tr', null,
        h('td', null, str(m.name)), h('td', null, h('code', null, str(m.url))),
        h('td', null, session(m)),
        h('td', { class: 'err' }, str(m.error))))));
    }

    // ── history cap ──

    function capDialog(store) {
      const s = obj(store);
      const used = num(s.used_bytes) ?? num(s.db_bytes) ?? 0;
      const input = h('input', {
        class: 'size-input', value: sizeText(s.max_bytes), placeholder: '5GB', spellcheck: 'false', autocomplete: 'off',
      });
      const result = h('div');
      let sending = false;
      async function save() {
        if (sending) return;
        const t = input.value.trim();
        if (!t) {
          fill(result, msg('bad', 'Enter a size such as 500MB or 5GB, or a number of bytes.'));
          return;
        }
        sending = true;
        bSave.disabled = true;
        try {
          const st = await api.settings({ history_max_bytes: /^\d+$/.test(t) && Number.isSafeInteger(Number(t)) ? Number(t) : t });
          dlg.close();
          const max = num(obj(st.store).max_bytes);
          flash(max === null ? 'History cap saved.' : `History cap set to ${fmtBytes(max)}.`, 'ok');
          refresh();
        } catch (e) {
          fill(result, errorBox(e));
        } finally {
          sending = false;
          bSave.disabled = false;
        }
      }
      const bSave = button('Save', () => save(), 'primary', 'Save (Enter); written to firewhen.yaml');
      input.addEventListener('keydown', (e) => {
        if (e.key === 'Enter') { e.preventDefault(); save(); }
      });
      const dlg = modal('Change the history cap',
        h('h2', null, 'History cap'),
        dbBar(s),
        h('label', { class: 'row' }, 'Cap ', input, h('span', { class: 'muted small' }, '500MB, 5GB or a number of bytes')),
        h('p', { class: 'muted small' }, `Lowering it below what is used now (${fmtBytes(used)}) deletes the oldest history right away; at least 1MB.`),
        result,
        h('div', { class: 'row' }, bSave, button('Cancel', () => dlg.close())));
      input.select();
    }

    function render() {
      if (!last) return;
      const key = focusKey(el);
      renderStatus(last.st);
      fill(body, triggersTable(last.ls), rulesTable(last.ls), mcpTable(last.st));
      restoreFocus(el, key);
    }

    const refresh = refresher(async () => {
      let st;
      let ls;
      try {
        [st, ls] = await Promise.all([api.status(), api.list()]);
      } catch (e) {
        fill(body, errorBox(e));
        return;
      }
      app.listing = ls;
      if (typeof st.paused === 'boolean') app.paused = st.paused;
      last = { st, ls };
      render();
    }, 1000);

    return { el, nav: 'overview', title: 'Overview', start: refresh.now, live: () => refresh(), destroy: refresh.cancel };
  }

  // ─────────────────────────────── runs ───────────────────────────────

  // full: the Runs page (rule, trigger, queue, reason); compact: one rule's recent runs.
  function runsTable(runs, full = true) {
    const rows = runs.filter(isObj).map((r) => {
      const tr = h('tr', { class: 'click' },
        h('td', null, h('a', { href: runHref(r.id) }, str(r.id))),
        full ? h('td', null, str(r.rule)) : null,
        full ? h('td', null, r.trigger ? [typeIcon(sourceOf(r.trigger)), str(r.trigger)] : null) : null,
        h('td', null, statusBadge(r.status)),
        h('td', null, when(r.started_ms)),
        h('td', { class: 'num' }, r.status === 'running' ? h('span', { class: 'muted' }, 'running') : fmtDur(r.duration_ms)),
        full ? h('td', { class: 'num' }, fmtDur(r.queue_ms)) : null,
        full ? h('td', { class: 'muted' }, str(r.reason)) : null);
      tr.addEventListener('click', (e) => { if (!e.target.closest('a')) location.hash = runHref(r.id); });
      return tr;
    });
    const headers = full
      ? ['Run', 'Rule', 'Trigger', 'Status', 'Started', ['Duration', 'num'], ['Queue', 'num'], 'Reason']
      : ['Run', 'Status', 'Started', ['Duration', 'num']];
    return table(headers, rows, 'No runs match.');
  }

  function runsView(params) {
    const LIMIT = 50;
    const f = { rule: params.get('rule') || '', status: params.get('status') || '', before: params.get('before') || '' };
    const hashFor = (p) => {
      const q = new URLSearchParams();
      for (const [k, v] of Object.entries(p)) if (v) q.set(k, v);
      const s = q.toString();
      return `#/runs${s ? `?${s}` : ''}`;
    };
    const go = (change) => { location.hash = hashFor(Object.assign({}, f, { before: '' }, change)); };

    const ruleSel = h('select', { onchange: () => go({ rule: ruleSel.value }), 'aria-label': 'Rule' },
      h('option', { value: '' }, 'All rules'), f.rule ? h('option', { value: f.rule, selected: true }, f.rule) : null);
    const statusSel = h('select', { onchange: () => go({ status: statusSel.value }), 'aria-label': 'Status' },
      h('option', { value: '' }, 'All statuses'),
      STATUSES.map((s) => h('option', { value: s, selected: s === f.status }, s.replace('_', ' '))));
    const pager = h('span', { class: 'pager' });
    const body = h('div', null, h('p', { class: 'muted' }, 'Loading…'));
    const el = h('div', { class: 'view' },
      h('div', { class: 'toolbar' }, h('h1', null, 'Runs'), ruleSel, statusSel,
        f.before ? h('span', { class: 'muted small' }, `older than run ${f.before}`) : null,
        h('span', { class: 'spacer' }), pager),
      body);

    let rulesFilled = false;
    function fillRules(ls) {
      if (rulesFilled || !ls) return;
      rulesFilled = true;
      for (const r of ls.rules) {
        if (isObj(r) && r.name && r.name !== f.rule) ruleSel.append(h('option', { value: r.name }, r.name));
      }
    }

    const refresh = refresher(async () => {
      const ls = listing().catch(() => null);
      let runs;
      try {
        runs = await api.runs({ rule: f.rule, status: f.status, before: f.before, limit: LIMIT });
      } catch (e) {
        fill(body, errorBox(e));
        return;
      }
      fillRules(await ls);
      const lastId = runs.length ? obj(runs[runs.length - 1]).id : null;
      const links = () => [
        f.before ? h('a', { class: 'btn', href: hashFor(Object.assign({}, f, { before: '' })) }, '« Newest') : null,
        runs.length >= LIMIT && lastId !== null && lastId !== undefined
          ? h('a', { class: 'btn', href: hashFor(Object.assign({}, f, { before: String(lastId) })) }, 'Older »') : null];
      fill(pager, links());
      fill(body, runsTable(runs), h('div', { class: 'pager bottom' }, links()));
    }, 1000);

    return {
      el, nav: 'runs', title: 'Runs', start: refresh.now, destroy: refresh.cancel,
      live(type, d) {
        if (type === 'reconnected') refresh();
        if ((type === 'run_started' || type === 'run_finished') && !f.before) {
          const r = obj(d.run);
          if ((!f.rule || r.rule === f.rule)) refresh();
        }
      },
    };
  }

  function stepSort(a, b) {
    return (num(a.started_ms) ?? 0) - (num(b.started_ms) ?? 0)
      || str(a.step).localeCompare(str(b.step), undefined, { numeric: true })
      || (num(a.attempt) ?? 0) - (num(b.attempt) ?? 0);
  }

  // Step attempts as horizontal bars on the run's time axis; overlapping (parallel) steps stack.
  function timeline(run, steps) {
    if (!steps.length) return h('p', { class: 'muted' }, 'No steps recorded.');
    const starts = steps.map((s) => num(s.started_ms)).filter((x) => x !== null);
    const first = Math.min(...[num(run.started_ms), ...starts].filter((x) => x !== null));
    const t0 = Number.isFinite(first) ? first : 0;
    const ends = steps.map((s) => (num(s.started_ms) ?? t0) + (num(s.duration_ms) ?? 0));
    const t1 = Math.max(num(run.ended_ms) ?? 0, ...ends, run.status === 'running' ? Date.now() : 0);
    const span = Math.max(1, t1 - t0);
    const pct = (x) => `${Math.max(0, Math.min(100, (x / span) * 100))}%`;
    const rows = steps.map((s) => {
      const start = (num(s.started_ms) ?? t0) - t0;
      const d = num(s.duration_ms) ?? 0;
      const cls = s.kind === 'parallel' ? 'group' : s.skipped ? 'skip' : s.ok ? 'ok' : 'fail';
      const bar = h('div', { class: `tl-bar ${cls}`, title: `${s.step}: ${s.skipped ? 'skipped' : fmtDur(d)} (+${fmtDur(start)})` });
      bar.style.left = pct(start);
      bar.style.width = pct(d);
      const depth = (str(s.step).match(/\./g) || []).length;
      const label = h('div', { class: 'tl-label', title: str(s.step) }, str(s.step), num(s.attempt) > 1 ? h('span', { class: 'muted' }, ` #${s.attempt}`) : null);
      label.style.paddingLeft = `${depth}em`;
      return h('div', { class: 'tl-row' }, label, h('div', { class: 'tl-track' }, bar),
        h('div', { class: 'tl-dur num' }, s.skipped ? 'skipped' : fmtDur(d)));
    });
    const axis = h('div', { class: 'tl-row tl-axis' }, h('div'),
      h('div', { class: 'tl-ticks' }, [0, 0.25, 0.5, 0.75, 1].map((f) => {
        const t = h('span', null, f === 0 ? '0' : fmtDur(span * f));
        t.style.left = `${f * 100}%`;
        return t;
      })), h('div'));
    return h('div', { class: 'timeline' }, rows, axis);
  }

  function actionResultLine(r) {
    r = obj(r);
    return [
      r.ok ? badge('ok', 's-ok') : badge('failed', 's-failed'),
      r.exit !== null && r.exit !== undefined ? h('span', { class: 'chip' }, `exit ${r.exit}`) : null,
      r.status !== null && r.status !== undefined ? h('span', { class: 'chip' }, `HTTP ${r.status}`) : null,
      h('span', { class: 'chip' }, fmtDur(r.duration_ms)),
      num(r.wait_ms) ? h('span', { class: 'chip muted', title: 'waited for a free action slot' }, `waited ${fmtDur(r.wait_ms)}`) : null,
    ];
  }

  function runDetailView(id) {
    const body = h('div', null, h('p', { class: 'muted' }, 'Loading…'));
    const el = h('div', { class: 'view' }, body);
    const open = new Map(); // <details> key → open, as toggled by the user

    function det(key, summary, content, defOpen) {
      const d = h('details', { class: 'out' }, h('summary', null, summary), content);
      d.open = open.has(key) ? open.get(key) : defOpen;
      d.addEventListener('toggle', () => open.set(key, d.open));
      return d;
    }

    function outputs(s, key) {
      const parts = [];
      for (const [field, label] of [['out', 'stdout'], ['err', 'stderr']]) {
        const text = str(s[field]);
        if (!text) continue;
        const trunc = s[`${field}_truncated`] ? ' · truncated: first and last half kept' : '';
        parts.push(det(`${key}:${field}`, `${label} · ${fmtBytes(utf8.encode(text).length)}${trunc}`, pre(text),
          field === 'err' && !s.ok && !s.skipped));
      }
      return parts;
    }

    function render(d) {
      const r = obj(d.run);
      const steps = arr(d.steps).filter(isObj).slice().sort(stepSort);
      const ruleInfo = app.listing ? byName(app.listing.rules).get(r.rule) : null;
      const changed = ruleInfo && ruleInfo.running_hash && r.rule_hash && ruleInfo.running_hash !== r.rule_hash;
      const head = h('div', { class: 'toolbar' },
        h('h1', null, `Run ${str(r.id) || id}`), statusBadge(r.status),
        r.reason ? h('span', { class: 'muted' }, str(r.reason)) : null,
        h('span', { class: 'spacer' }),
        r.rule ? h('a', { class: 'btn', href: `#/runs?rule=${encodeURIComponent(r.rule)}` }, 'Runs of this rule') : null);
      const info = kv([
        ['Rule', r.rule ? h('a', { href: editHref('rule', r.rule) }, r.rule) : dash()],
        ['Trigger', r.trigger ? triggerLink(r.trigger) : dash()],
        ['Event', str(r.event_id) || dash()],
        ['Queued', when(r.queued_ms)],
        ['Started', when(r.started_ms)],
        ['Ended', r.ended_ms ? when(r.ended_ms) : h('span', { class: 'muted' }, r.status === 'running' ? 'still running' : '–')],
        ['Duration', fmtDur(r.duration_ms)],
        ['Queue time', fmtDur(r.queue_ms)],
        ['Rule version', [h('code', null, shortHash(r.rule_hash)),
          changed ? h('span', { class: 'muted' }, ' · the rule has changed since this run') : null]],
      ]);
      const stepList = steps.map((s) => {
        const key = `${s.step}:${s.attempt}`;
        return h('div', { class: 'step' },
          h('div', { class: 'step-head' }, h('b', null, str(s.step)),
            num(s.attempt) > 1 ? h('span', { class: 'muted' }, `attempt ${s.attempt}`) : null,
            h('span', { class: 'chip' }, str(s.kind) || '?'),
            s.skipped ? badge('skipped', 's-skipped') : actionResultLine(s),
            h('span', { class: 'muted small' }, num(s.started_ms) ? absTime(s.started_ms) : '')),
          s.error ? h('div', { class: 'err' }, str(s.error)) : null,
          outputs(s, key));
      });
      fill(body, head, info,
        section('Steps', timeline(r, steps), stepList),
        section('Event', d.event ? det('event', `event ${obj(d.event).id ?? ''} · ${str(obj(d.event).kind)}`, pre(jsonText(d.event, 2)), true)
          : h('p', { class: 'muted' }, 'Not in history (trimmed or never recorded).')),
        section('Rule as it ran', d.rule_text ? det('rule', `rules/${str(r.rule)}.yaml · ${shortHash(r.rule_hash)}`, pre(str(d.rule_text), 'block code'), false)
          : h('p', { class: 'muted' }, 'This version of the rule is not in history.')));
    }

    const refresh = refresher(async () => {
      let d;
      try {
        d = await api.run(id);
      } catch (e) {
        fill(body, e.status === 404
          ? msg('warn', `Run ${id} is not in history (it may have been trimmed).`, [], h('a', { href: '#/runs' }, 'All runs'))
          : errorBox(e));
        return;
      }
      if (!app.listing) { try { await listing(); } catch { /* only used for the "rule changed" hint */ } }
      render(d);
    }, 500);

    return {
      el, nav: 'runs', title: `Run ${id}`, start: refresh.now, destroy: refresh.cancel,
      live(type, d) {
        if (type === 'reconnected') refresh();
        else if (type === 'step' && String(obj(d.step).run_id) === String(id)) refresh();
        else if ((type === 'run_started' || type === 'run_finished') && String(obj(d.run).id) === String(id)) refresh();
      },
    };
  }

  // ─────────────────────────────── editor ───────────────────────────────

  // Monospace textarea with line numbers, Tab/Shift-Tab indentation and auto-indent.
  function codeEditor(onChange) {
    const gutter = h('div', { class: 'gutter', 'aria-hidden': 'true' });
    const ta = h('textarea', {
      class: 'code', spellcheck: 'false', autocapitalize: 'off', autocomplete: 'off', wrap: 'off', 'aria-label': 'YAML',
    });
    const el = h('div', { class: 'code-editor' }, gutter, ta);
    let lines = 0;
    let escaped = false; // Esc, then Tab, moves focus out instead of indenting

    function renumber() {
      let n = 1;
      for (let i = ta.value.indexOf('\n'); i !== -1; i = ta.value.indexOf('\n', i + 1)) n++;
      if (n !== lines) {
        lines = n;
        let s = '';
        for (let i = 1; i <= n; i++) s += `${i}\n`;
        gutter.textContent = s;
      }
      gutter.scrollTop = ta.scrollTop;
    }

    function insert(text) {
      // execCommand keeps the browser's undo history; setRangeText is the fallback.
      const ok = text !== '' && document.execCommand && document.execCommand('insertText', false, text);
      if (!ok) {
        ta.setRangeText(text, ta.selectionStart, ta.selectionEnd, 'end');
        ta.dispatchEvent(new Event('input', { bubbles: true }));
      }
    }

    ta.addEventListener('keydown', (e) => {
      if (e.key === 'Escape') { escaped = true; return; }
      if (e.key === 'Tab' && !e.ctrlKey && !e.metaKey && !e.altKey) {
        if (escaped) { escaped = false; return; }
        e.preventDefault();
        const { selectionStart: s, selectionEnd: t, value: v } = ta;
        if (!e.shiftKey && !v.slice(s, t).includes('\n')) { insert('  '); return; }
        const ls = v.lastIndexOf('\n', s - 1) + 1;
        let le = v.indexOf('\n', t > s && v[t - 1] === '\n' ? t - 1 : t);
        if (le === -1) le = v.length;
        const block = v.slice(ls, le);
        const out = e.shiftKey ? block.replace(/^ {1,2}/gm, '') : block.replace(/^/gm, '  ');
        if (out === block) return;
        ta.setSelectionRange(ls, le);
        insert(out);
        ta.setSelectionRange(ls, ls + out.length);
        return;
      }
      escaped = false;
      if (e.key === 'Enter' && !e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey && !e.isComposing) {
        const { selectionStart: s, value: v } = ta;
        const line = v.slice(v.lastIndexOf('\n', s - 1) + 1, s);
        let indent = line.match(/^ */)[0];
        const item = line.match(/^( *)- /);
        if (/:\s*$/.test(line)) indent += '  ';
        else if (item) indent = `${item[1]}  `;
        e.preventDefault();
        insert(`\n${indent}`);
      }
    });
    ta.addEventListener('input', () => { renumber(); onChange(); });
    ta.addEventListener('scroll', () => { gutter.scrollTop = ta.scrollTop; });

    return {
      el,
      ta,
      get value() { return ta.value; },
      set value(v) { ta.value = v; renumber(); },
    };
  }

  function starter(kind, on) {
    if (kind === 'trigger') {
      return `description: What this trigger watches.

# Wake source: at most one. With none, the trigger is event-only (woken by Emit).
every: 5m
# cron: "0 9 * * 1-5"               # 5 fields, or 6 with seconds first; in tz
# at: "2026-12-01 09:00"            # once; RFC 3339, or local time in tz
# file: ../inbox                    # changes under this path (recursive; relative to config/)
# stream: [tail, -n, "0", -F, ../app.log]      # each stdout line is a wake

# if: wake.kind == "manual"         # skip the wake unless true (CEL)

# Optional probe: read a value on each wake; the trigger then fires only when the value
# changes. The first value is a baseline and does not fire.
# probe:
#   http: {url: "https://example.com/"}
#   timeout: 20s
# value: size(probe.out)            # CEL over probe and wake; default: the probe's JSON or text
# value: date(wake.at, tz)          # e.g. the local date: fires on the first wake of each day
# settle: 30s                       # fire only once the new value has held this long

# once: true                        # fire once, then turn off (writes enabled: false);
#                                   # enabling it again (button or an enable: step) re-arms it
`;
    }
    return `description: What this rule does.
# Trigger names; any one of them fires the rule.
on: [${on || 'heartbeat'}]
# if: event.kind != "test"          # run only when true (CEL over event, state, now)
# cooldown: 10m
# concurrency: 1
# overlap: queue                    # queue | drop | replace
# timeout: 10m

do:
  - id: hello
    exec: [echo, "{{ event.trigger }} fired at {{ event.at }}"]   # an argument list, no shell
    stdin: ""                       # default: the event as JSON
  # - parallel:
  #     - id: page
  #       http: {url: "https://example.com/"}
  #       on_error: continue
  #     - exec: [note, "checking"]
  # - if: steps.hello.ok
  #   exec: [note, "{{ trim(steps.hello.out) }}"]
  #   retry: {attempts: 3, backoff: 2s}
  # - enable: [other-trigger]       # or disable: [...]: turn triggers on or off
  # - emit: other-trigger           # fire a trigger (kind "rule"), with optional data:
  #   data: {from: "{{ event.trigger }}"}
  # - script: |                      # an embedded script; its shebang picks the interpreter
  #     #!/bin/sh
  #     printf '%s\n' "$TRIGGER" >> fired.log
  #   env: {TRIGGER: "{{ event.trigger }}"}
  # - exec: [pi, -p, --no-session]
  #   stdin: {template: prompt.md}  # one of the templates below

# templates:                        # named texts for stdin: {template: <name>}
#   prompt.md: |
#     Summarise what {{ event.trigger }} reported: {{ json(event.data) }}
`;
  }

  function actionEl(a) {
    a = obj(a);
    const rows = [];
    if (a.kind === 'exec') {
      if (a.script !== null && a.script !== undefined) {
        rows.push(h('code', null, 'script'));
        rows.push(pre(clip(str(a.script)), 'block small'));
      } else rows.push(h('code', null, argvText(a.argv)));
      rows.push(h('div', { class: 'small' }, 'stdin: ',
        a.stdin === null || a.stdin === undefined ? h('span', { class: 'muted' }, 'the event as JSON (default)')
          : a.stdin === '' ? h('span', { class: 'muted' }, 'empty') : pre(clip(str(a.stdin)), 'block small')));
      const env = pairs(a.env);
      if (env.length) rows.push(h('div', { class: 'small' }, 'env: ', h('code', null, env.map(([k, v]) => `${k}=${v}`).join(' '))));
      if (a.cwd) rows.push(h('div', { class: 'small' }, 'cwd: ', h('code', null, str(a.cwd))));
    } else if (a.kind === 'http') {
      rows.push(h('code', null, `${str(a.method) || 'GET'} ${str(a.url)}`));
      const hs = pairs(a.headers);
      if (hs.length) rows.push(h('div', { class: 'small' }, hs.map(([k, v]) => h('div', null, h('code', null, `${k}: ${v}`)))));
      if (a.body !== null && a.body !== undefined) rows.push(pre(clip(str(a.body)), 'block small'));
      if (a.conditional) rows.push(h('div', { class: 'small muted' }, 'conditional GET (ETag)'));
    } else if (a.kind === 'mcp') {
      rows.push(h('code', null, `mcp ${str(a.server)} / ${str(a.tool)}`));
      rows.push(pre(clip(jsonText(a.args === undefined ? {} : a.args, 2)), 'block small'));
    } else if (a.kind === 'enable' || a.kind === 'disable') {
      rows.push(h('div', null, h('code', null, a.kind), ' ',
        arr(a.triggers).map((n, k) => [k ? ', ' : '', triggerLink(str(n))])));
    } else if (a.kind === 'emit') {
      rows.push(h('div', null, h('code', null, 'emit'), ' ', triggerLink(str(a.trigger))));
      rows.push(pre(clip(jsonText(a.data === undefined ? {} : a.data, 2)), 'block small'));
    } else {
      rows.push(pre(clip(jsonText(a, 2)), 'block small'));
    }
    if (num(a.timeout)) rows.push(h('div', { class: 'small muted' }, `timeout ${fmtDur(a.timeout)}`));
    return rows;
  }

  function gateEl(g) {
    g = obj(g);
    const result = g.error ? badge('error', 's-failed') : g.result === true ? badge('true', 's-ok')
      : g.result === false ? badge('false', 's-skipped') : badge('unknown', 's-skipped');
    return [h('code', null, str(g.expr)), ' → ', result, g.error ? h('div', { class: 'err' }, str(g.error)) : null];
  }

  function testReportEl(rep, unsaved) {
    rep = obj(rep);
    const steps = arr(rep.steps).filter(isObj);
    const blocks = steps.map((s) => {
      const r = isObj(s.result) ? s.result : null;
      const kind = s.action ? obj(s.action).kind : !s.skipped && !s.error ? 'group' : null;
      const status = s.skipped ? badge('skipped', 's-skipped') : s.error ? badge('error', 's-failed')
        : r ? actionResultLine(r) : s.action ? badge('would run', 's-running') : null;
      return h('div', { class: 'step' },
        h('div', { class: 'step-head' }, h('b', null, str(s.id)), kind ? h('span', { class: 'chip' }, str(kind)) : null, status,
          s.gate ? h('span', { class: 'small' }, 'if ', gateEl(s.gate)) : null),
        s.error ? h('div', { class: 'err' }, str(s.error)) : null,
        r && r.error ? h('div', { class: 'err' }, str(r.error)) : null,
        s.action ? h('div', { class: 'action' }, actionEl(s.action)) : null,
        r && r.out ? h('details', { class: 'out' }, h('summary', null, 'stdout'), pre(str(r.out))) : null,
        r && r.err ? h('details', { class: 'out' }, h('summary', null, 'stderr'), pre(str(r.err))) : null);
    });
    const gate = rep.gate ? obj(rep.gate) : null;
    return h('div', { class: 'report' },
      rep.executed
        ? msg('ok', 'Executed for real.', [], rep.run_id !== null && rep.run_id !== undefined
          ? h('a', { href: runHref(rep.run_id) }, `Open run ${rep.run_id}`) : null)
        : msg('info', 'Dry run: gates evaluated and actions rendered; nothing ran.',
          ['Gates that read step results assume earlier steps succeeded (best effort).']),
      unsaved ? msg('warn', 'This used the saved version; your unsaved edits were not included.') : null,
      h('div', { class: 'gate' }, h('b', null, 'Rule if: '), gate ? gateEl(gate) : h('span', { class: 'muted' }, 'none (every event runs)'),
        gate && gate.result === false && !rep.executed ? h('div', { class: 'muted small' }, 'A real event like this would create no run.') : null),
      blocks.length ? blocks : h('p', { class: 'muted' }, 'No steps.'),
      h('details', { class: 'out' }, h('summary', null, 'Event used'), pre(jsonText(rep.event, 2))));
  }

  function editorView(kind, name, params) {
    const isNew = name === null;
    // Duplicate (?copy=<name>): a new object that starts from that one's saved text.
    const copyOf = isNew ? params.get('copy') : null;
    let copyText = null; // its text, once loaded
    let etag = null; // quoted hash of the version the editor holds
    let loaded = ''; // the text as loaded or last saved
    let info = null;
    let busy = false;
    let gone = false; // deleted or missing: nothing to guard

    const ed = codeEditor(() => updateDirty());
    const nameInput = isNew ? h('input', {
      class: 'name-input', placeholder: `${kind} name`, spellcheck: 'false', autocomplete: 'off',
      value: params.get('name') || '', 'aria-label': 'Name',
    }) : null;
    // New objects: the Template menu; '' = the starter, COPY = the duplicated object, else the name
    // of one of this kind's examples.
    const templateSel = isNew ? h('select', { class: 'template-select', 'aria-label': 'Template' }) : null;
    let templates = []; // this kind's examples, from /api/templates
    let shown = ''; // the template in the editor
    let starterOn = null; // the starter's `on:` for a new rule
    const headIcon = h('span'); // a trigger's type icon, once its status is known
    const dirtyEl = h('span', { class: 'dirty', hidden: true }, '● unsaved');
    const infoEl = h('div', { class: 'objinfo' });
    const noticeEl = h('div');
    const resultEl = h('div', { class: 'result' });
    const sideStatus = h('div');
    const sideHistory = h('div');

    const actions = [];
    const act = (label, fn, cls, title) => { const b = button(label, fn, cls, title); actions.push(b); return b; };
    const bValidate = act('Validate', () => validate(), null, 'Check the text without saving');
    const bSave = act('Save', () => save(), 'primary', 'Save (⌘/Ctrl+S); applies immediately');
    const bRevert = isNew ? null : act('Revert', () => revert(), null, 'Discard unsaved changes');
    const bDuplicate = isNew ? null : h('a', {
      class: 'btn', href: `#/new/${kind}?copy=${encodeURIComponent(name)}`,
      title: `A new ${kind} with this one's saved text; nothing is saved until you save it`,
    }, 'Duplicate');
    const bDelete = isNew ? null : act('Delete', () => del(), 'danger');

    const jsonBox = (placeholder, value) => h('textarea', { class: 'json', spellcheck: 'false', rows: 4, placeholder, value });
    let sideActions;
    let payloadBox = null;
    // The payload as last filled in from the rules; replaced on refresh until the user edits it.
    let payloadAuto = '{}';
    const payloadHint = h('p', { class: 'muted small' }, 'Wake the trigger now; this JSON becomes wake.data (and the event data when it fires).');
    let eventBox = null;
    if (isNew) {
      sideActions = h('p', { class: 'muted small' }, kind === 'rule' ? 'Save the rule to test or run it.' : 'Save the trigger to emit events to it.');
    } else if (kind === 'trigger') {
      payloadBox = jsonBox('{}', '{}');
      sideActions = section('Emit',
        payloadHint,
        payloadBox, h('div', { class: 'row' }, act('Emit', () => emit(), 'primary'),
          h('a', { class: 'btn', href: `#/new/rule?on=${encodeURIComponent(name)}` }, 'New rule on this trigger')));
    } else {
      eventBox = jsonBox('optional event JSON; empty = a test event');
      sideActions = section('Test',
        h('p', { class: 'muted small' }, 'Uses the saved version. Dry run evaluates the gates and renders each step without running anything. Run now runs the steps for real, ignoring cooldown and the rule\'s if.'),
        eventBox, h('div', { class: 'row' }, act('Test (dry run)', () => test(false)), act('Run now', () => test(true), 'primary')));
    }

    const el = h('div', { class: 'view editor-view' },
      h('div', { class: 'toolbar' },
        h('h1', null, isNew ? `New ${kind}` : [h('span', { class: 'muted' }, `${kind} `), headIcon, name]),
        nameInput, isNew ? h('label', { class: 'template' }, 'Template ', templateSel) : null,
        dirtyEl, h('span', { class: 'spacer' }), bValidate, bSave, bRevert, bDuplicate, bDelete),
      infoEl, noticeEl,
      h('div', { class: 'editor-cols' },
        h('div', { class: 'editor-main' }, ed.el,
          h('div', { class: 'hint muted small' }, 'Tab indents · Shift+Tab outdents · Esc then Tab leaves the editor · ⌘/Ctrl+S saves')),
        h('div', { class: 'editor-side' }, resultEl, sideActions, sideStatus, sideHistory)));

    const dirty = () => !gone && ed.value !== loaded;
    function updateDirty() { dirtyEl.hidden = !dirty(); }
    function setResult(...nodes) { fill(resultEl, ...nodes); }
    function setBusy(b) {
      busy = b;
      for (const x of actions) x.disabled = b;
    }

    function renderInfo() {
      if (isNew) {
        const about = shown === COPY ? `A copy of ${kind}s/${copyOf}.yaml, as saved.`
          : shown ? `Example: ${templateLabel(templates.find((x) => x.name === shown) || { name: shown })}.`
            : 'A starter with the common options, commented.';
        fill(infoEl, h('span', { class: 'muted small' },
          `${about} Choose a name (a–z, 0–9, "-" and "_", up to 64 characters) and save to create ${kind}s/<name>.yaml.`),
        shown === COPY ? msg('info', kind === 'rule'
          ? `Once saved, this copy runs on the same triggers as ${copyOf}: each event runs both, until you change its on: or its steps.`
          : `Once saved, this copy runs beside ${copyOf}; rules use it only once their on: names it.`) : null);
        return;
      }
      const i = obj(info);
      fill(infoEl,
        h('span', { class: 'muted small' }, str(i.path)), ' ',
        objectState(i), i.enabled !== false && i.valid !== false ? badge('valid', 's-ok') : null,
        i.hash ? h('span', { class: 'muted small' }, ` hash ${shortHash(i.hash)}`) : null,
        i.valid !== false && i.running_hash && i.hash && i.running_hash !== i.hash
          ? h('span', { class: 'muted small' }, ` · running ${shortHash(i.running_hash)}`) : null,
        i.error ? msg('bad', i.running_hash
          ? 'The file on disk is invalid; its last valid version keeps running.'
          : 'The file on disk is invalid and nothing runs from it.', [str(i.error)]) : null);
    }

    const clipText = (s, n) => (s.length > n ? `${s.slice(0, n - 1)}…` : s);

    // Triggers by type (with a probe: fires on change); rules by name and description.
    function templateLabel(t) {
      if (kind === 'trigger' && TRIGGER_TYPES[t.source]) {
        return `${typeText(t.source)}${t.probe ? ', with a probe (fires when a value changes)' : ''}`;
      }
      return t.description ? `${t.name}: ${clipText(str(t.description), 60)}` : t.name;
    }

    function fillTemplates() {
      fill(templateSel, copyText !== null ? h('option', { value: COPY }, `copy of ${copyOf}`) : null,
        h('option', { value: '' }, 'starter (common options)'),
        templates.map((t) => h('option', { value: t.name, title: str(t.description) }, templateLabel(t))));
      templateSel.value = shown;
    }

    // Fill the editor with a template. A rule opened for one trigger (?on=) keeps that trigger.
    function applyTemplate(key) {
      const t = templates.find((x) => x.name === key);
      let text = key === COPY ? copyText : t ? str(t.text) : starter(kind, starterOn);
      const on = params.get('on');
      if (t && kind === 'rule' && on) text = text.replace(/^on:[ \t]*\S.*$/m, `on: [${on}]`);
      shown = key === COPY || t ? key : '';
      ed.value = text;
      loaded = text;
      updateDirty();
      renderInfo();
    }

    if (isNew) {
      templateSel.addEventListener('change', () => {
        if (dirty() && !confirm('Replace your edits with this template?')) {
          templateSel.value = shown;
          return;
        }
        applyTemplate(templateSel.value);
      });
    }

    function applyFile(file, tag) {
      file = obj(file);
      info = obj(file.info);
      etag = tag || api.quoted(info.hash);
      loaded = str(file.text);
      ed.value = loaded;
      fill(noticeEl);
      updateDirty();
      renderInfo();
    }

    async function reloadFromDisk() {
      try {
        const r = await api.get(kind, name);
        applyFile(r.file, r.etag);
        setResult(msg('info', 'Reloaded from disk.'));
      } catch (e) {
        setResult(errorBox(e));
      }
    }

    async function revert() {
      if (dirty() && !confirm('Discard your unsaved changes?')) return;
      await reloadFromDisk();
    }

    async function validate() {
      setBusy(true);
      try {
        const r = await api.validate(kind, ed.value);
        setResult(r.ok
          ? msg('ok', 'Valid.', r.warnings.map((w) => `warning: ${w}`))
          : msg('bad', 'Invalid.', [...r.errors, ...r.warnings.map((w) => `warning: ${w}`)]));
      } catch (e) {
        setResult(errorBox(e));
      } finally {
        setBusy(false);
      }
    }

    function conflictMsg(currentHash) {
      return msg('warn', 'Not saved: the file changed on disk since you opened it.',
        [currentHash ? `It now has hash ${shortHash(currentHash)}.` : 'It no longer exists on disk.'],
        h('div', { class: 'row' },
          button('Reload from disk (discard my edits)', () => reloadFromDisk()),
          button(currentHash ? 'Overwrite with my version' : 'Recreate with my version',
            () => save({ ifMatch: api.quoted(currentHash) }), 'danger')));
    }

    async function save(opts = {}) {
      if (busy || (gone && !isNew)) return;
      const text = ed.value;
      let target = name;
      if (isNew) {
        target = nameInput.value.trim();
        if (!NAME_RE.test(target)) {
          setResult(msg('bad', 'Choose a valid name first.', ['1–64 characters: a–z, 0–9, "-" and "_", starting with a letter or digit.']));
          nameInput.focus();
          return;
        }
      }
      setBusy(true);
      try {
        if (isNew && !opts.overwrite) {
          app.listing = await api.list();
          if (app.listing[`${kind}s`].some((o) => isObj(o) && o.name === target)) {
            setResult(msg('warn', `A ${kind} named "${target}" already exists.`, [],
              h('div', { class: 'row' }, h('a', { class: 'btn', href: editHref(kind, target) }, 'Open it'),
                button('Overwrite it', () => save({ overwrite: true }), 'danger'))));
            return;
          }
        }
        const ifMatch = 'ifMatch' in opts ? opts.ifMatch : isNew ? null : etag;
        const r = await api.put(kind, target, text, ifMatch);
        const warnings = arr(r.outcome.warnings).map((w) => `warning: ${w}`);
        const title = `${r.created ? 'Created' : 'Saved'} ${kind}s/${target}.yaml.`;
        loaded = text;
        if (isNew) {
          gone = true; // leaving this view is fine now
          flash(title, 'ok', warnings);
          location.replace(editHref(kind, target));
          return;
        }
        if (isObj(r.outcome.info)) info = r.outcome.info;
        etag = r.etag || etag;
        fill(noticeEl);
        updateDirty();
        renderInfo();
        setResult(msg('ok', title, warnings));
        sideRefresh();
      } catch (e) {
        if (e.status === 409) setResult(conflictMsg(obj(e.body).current_hash));
        else if (e.status === 422) setResult(msg('bad', 'Not saved: the text is invalid.', arr(obj(e.body).errors).length ? arr(e.body.errors) : [e.message]));
        else setResult(errorBox(e));
      } finally {
        setBusy(false);
      }
    }

    async function del(opts = {}) {
      if (busy) return;
      if (!opts.force && !confirm(`Delete ${kind} "${name}"?\n\nThis deletes ${str(obj(info).path) || 'its file'}${kind === 'trigger' ? ' and stops the trigger' : ''}.`)) return;
      setBusy(true);
      try {
        await api.remove(kind, name, 'ifMatch' in opts ? opts.ifMatch : etag);
        gone = true;
        app.listing = null;
        flash(`Deleted ${kind} ${name}.`, 'ok');
        location.hash = '#/';
      } catch (e) {
        if (e.status === 409) {
          setResult(msg('warn', 'Not deleted: the file changed on disk since you opened it.', [],
            h('div', { class: 'row' }, button('Reload from disk', () => reloadFromDisk()),
              button('Delete anyway', () => del({ force: true, ifMatch: null }), 'danger'))));
        } else {
          setResult(errorBox(e));
        }
      } finally {
        setBusy(false);
      }
    }

    function parseBox(box, what) {
      const t = box.value.trim();
      if (!t) return { value: undefined };
      try {
        return { value: JSON.parse(t) };
      } catch (e) {
        setResult(msg('bad', `The ${what} is not valid JSON.`, [e.message]));
        return null;
      }
    }

    async function test(execute) {
      const ev = parseBox(eventBox, 'event');
      if (!ev) return;
      setBusy(true);
      setResult(h('p', { class: 'muted' }, execute ? 'Running… (progress also shows under Runs)' : 'Testing…'));
      try {
        setResult(testReportEl(await api.test(name, { event: ev.value, execute }), dirty()));
      } catch (e) {
        setResult(errorBox(e));
      } finally {
        setBusy(false);
      }
    }

    async function emit() {
      const p = parseBox(payloadBox, 'payload');
      if (!p) return;
      setBusy(true);
      try {
        const r = await api.emit(name, p.value === undefined ? {} : p.value);
        setResult(r.fired
          ? msg('ok', `Fired event ${str(r.event_id)}.`, [r.note])
          : msg('info', 'Not fired.', [r.note || 'The trigger did not fire for this wake.']));
        sideRefresh();
      } catch (e) {
        setResult(errorBox(e));
      } finally {
        setBusy(false);
      }
    }

    // A config reload: pick up changes on disk, unless they would overwrite unsaved edits.
    const diskCheck = refresher(async () => {
      if (isNew || gone || busy) return;
      let r;
      try {
        r = await api.get(kind, name);
      } catch (e) {
        if (e.status === 404) fill(noticeEl, msg('warn', 'This file was deleted on disk. Saving recreates it.'));
        return;
      }
      if (r.etag === etag) {
        info = obj(r.file.info);
        renderInfo();
      } else if (!dirty() || ed.value === str(r.file.text)) {
        applyFile(r.file, r.etag);
      } else {
        fill(noticeEl, msg('warn', 'The file changed on disk. Saving will ask before overwriting it.', [],
          h('div', { class: 'row' }, button('Reload from disk (discard my edits)', () => reloadFromDisk()))));
      }
    }, 500);

    function eventItem(e) {
      return h('details', { class: 'out' },
        h('summary', null, when(e.at_ms), ' ', h('span', { class: 'chip' }, str(e.kind)), ' ', e.value !== null && e.value !== undefined ? valueEl(e.value, 40) : null),
        pre(jsonText({ id: e.id, value: e.value, prev: e.prev, data: e.data }, 2)));
    }

    // Output is only stored when the value changed or the probe failed.
    function probeItem(p) {
      const line = [when(p.at_ms), ' ',
        p.ok ? badge('ok', 's-ok') : badge('failed', 's-failed'), ' ',
        p.changed ? [badge('changed', 's-running'), ' '] : null,
        h('span', { class: 'chip' }, fmtDur(p.duration_ms)), ' ',
        p.ok ? valueEl(p.value, 40) : h('span', { class: 'err' }, oneLine(str(p.error), 60))];
      const text = [p.error, p.output].filter(Boolean).map(str).join('\n\n');
      return text ? h('details', { class: 'out' }, h('summary', null, line), pre(clip(text, 20000))) : h('div', { class: 'item' }, line);
    }

    const sideRefresh = refresher(async () => {
      if (isNew || gone) return;
      if (kind === 'trigger') {
        const [ls, evs, prs] = await Promise.allSettled([api.list(), api.events({ trigger: name, limit: 10 }), api.probes({ trigger: name, limit: 10 })]);
        if (ls.status === 'fulfilled') {
          app.listing = ls.value;
          const s = obj(byName(ls.value.trigger_status).get(name));
          fill(headIcon, typeIcon(str(s.source)));
          fill(payloadHint, 'Wake the trigger now. ', dataHint(s.data_used));
          if (payloadBox && payloadBox.value === payloadAuto) {
            payloadAuto = skeletonText(s.data_used, s.source);
            payloadBox.value = payloadAuto;
          }
          const rules = ls.value.rule_status.filter((r) => isObj(r) && arr(r.on).includes(name)).map((r) => r.name);
          fill(sideStatus, section('Status', kv([
            ['Wake', s.wake ? h('code', null, s.wake) : dash()],
            ['Running', typeof s.running === 'boolean' ? (s.running ? badge('yes', 's-ok') : badge('no', 's-skipped')) : dash()],
            ['Next wake', when(s.next_ms)],
            ['Last wake', when(s.last_wake_ms)],
            ['Last fired', when(s.last_fired_ms)],
            ['Value', s.value === null || s.value === undefined ? dash()
              : h('details', { class: 'out' }, h('summary', null, valueEl(s.value, 50)), pre(clip(jsonText(s.value, 2), 20000)))],
            s.error ? ['Error', h('span', { class: 'err' }, str(s.error))] : null,
            ['Rules', rules.length ? rules.map((r, k) => [k ? ', ' : '', h('a', { href: editHref('rule', r) }, r)]) : h('span', { class: 'muted' }, 'none listen to it')],
          ])));
        } else {
          fill(sideStatus, errorBox(ls.reason));
        }
        fill(sideHistory,
          section('Recent events', evs.status === 'fulfilled'
            ? (evs.value.length ? evs.value.filter(isObj).map(eventItem) : h('p', { class: 'muted small' }, 'None yet.'))
            : errorBox(evs.reason)),
          section('Recent probes', prs.status === 'fulfilled'
            ? (prs.value.length ? prs.value.filter(isObj).map(probeItem) : h('p', { class: 'muted small' }, 'None (no probe, or none run yet).'))
            : errorBox(prs.reason)));
      } else {
        const [ls, runs] = await Promise.allSettled([api.list(), api.runs({ rule: name, limit: 10 })]);
        if (ls.status === 'fulfilled') {
          app.listing = ls.value;
          const s = obj(byName(ls.value.rule_status).get(name));
          const triggers = byName(ls.value.triggers);
          const cool = num(s.cooldown_until_ms);
          fill(sideStatus, section('Status', kv([
            ['On', arr(s.on).length ? arr(s.on).map((t, k) => [k ? ', ' : '', triggers.has(t) ? triggerLink(t)
              : h('span', { class: 'muted', title: 'no trigger with this name' }, `${t}?`)]) : dash()],
            ['Active runs', fmtNum(s.active_runs ?? 0)],
            ['Queued', fmtNum(s.queued ?? 0)],
            ['Last run', s.last_run_ms ? [when(s.last_run_ms), ' ', statusBadge(s.last_status)] : dash()],
            ['Cooldown until', cool && cool > Date.now() ? when(cool) : dash()],
          ])));
        } else {
          fill(sideStatus, errorBox(ls.reason));
        }
        fill(sideHistory, section('Recent runs',
          runs.status === 'fulfilled' ? runsTable(runs.value, false) : errorBox(runs.reason),
          h('p', { class: 'small' }, h('a', { href: `#/runs?rule=${encodeURIComponent(name)}` }, 'All runs of this rule »'))));
      }
    }, 1000);

    // The first free "<name>-copy", "<name>-copy-2", …, kept within 64 characters.
    function copyName(taken) {
      for (let i = 1; ; i++) {
        const suffix = i === 1 ? '-copy' : `-copy-${i}`;
        const n = `${copyOf.slice(0, 64 - suffix.length).replace(/[-_]+$/, '')}${suffix}`;
        if (!taken.has(n)) return n;
      }
    }

    async function startCopy() {
      try {
        const r = await api.get(kind, copyOf);
        copyText = str(obj(r.file).text);
      } catch (e) {
        setResult(msg('bad', `Can't copy ${kind} "${copyOf}"; showing the starter.`, [e.status === 404 ? 'It no longer exists.' : e.message]));
        document.title = `New ${kind} · firewhen`;
        return false;
      }
      if (!nameInput.value) {
        let taken = new Set();
        try { taken = new Set(byName((await listing())[`${kind}s`]).keys()); } catch { /* the first suggestion */ }
        nameInput.value = copyName(taken);
      }
      return true;
    }

    async function start() {
      if (isNew) {
        const copied = copyOf !== null && await startCopy();
        let on = params.get('on');
        if (!on && kind === 'rule') {
          try {
            const ls = await listing();
            const t = ls.triggers.find((x) => isObj(x) && x.enabled !== false && x.valid !== false) || ls.triggers[0];
            on = t ? t.name : null;
          } catch { /* the starter's default */ }
        }
        starterOn = on;
        fillTemplates();
        applyTemplate(copied ? COPY : '');
        if (copied) nameInput.select();
        (nameInput.value && !copied ? ed.ta : nameInput).focus();
        api.templates().then((all) => {
          const order = Object.keys(TRIGGER_TYPES);
          const rank = (t) => (order.includes(t.source) ? order.indexOf(t.source) : order.length);
          templates = all.filter((t) => isObj(t) && t.kind === kind && t.name).sort((a, b) => rank(a) - rank(b));
          fillTemplates();
        }, () => { /* the starter only */ });
        return;
      }
      try {
        const r = await api.get(kind, name);
        applyFile(r.file, r.etag);
      } catch (e) {
        gone = true;
        fill(el, e.status === 404
          ? msg('warn', `No ${kind} named "${name}".`, [],
            h('div', { class: 'row' }, h('a', { class: 'btn', href: `#/new/${kind}?name=${encodeURIComponent(name)}` }, `Create ${kind} ${name}`),
              h('a', { class: 'btn', href: '#/' }, 'Overview')))
          : errorBox(e));
        return;
      }
      sideRefresh.now();
    }

    const onKey = (e) => {
      if ((e.metaKey || e.ctrlKey) && !e.altKey && str(e.key).toLowerCase() === 's') {
        e.preventDefault();
        save();
      }
    };
    document.addEventListener('keydown', onKey);

    return {
      el, nav: 'overview', title: isNew ? (copyOf ? `Copy of ${kind} ${copyOf}` : `New ${kind}`) : `${kind} ${name}`, start, dirty,
      destroy() {
        document.removeEventListener('keydown', onKey);
        diskCheck.cancel();
        sideRefresh.cancel();
      },
      live(type, d) {
        if (type === 'config_reloaded' || type === 'reconnected') { diskCheck(); sideRefresh(); return; }
        if (kind === 'trigger') {
          if ((type === 'fired' && obj(d.event).trigger === name) || (type === 'probe' && obj(d.probe).trigger === name)) sideRefresh();
        } else if ((type === 'run_started' || type === 'run_finished') && obj(d.run).rule === name) {
          sideRefresh();
        }
      },
    };
  }

  // ─────────────────────────────── performance ───────────────────────────────

  // Line chart as inline SVG; pts = [[t_ms, y]] sorted by time; breaks lines across gaps.
  function chart(title, pts, fy, x0, x1) {
    pts = pts.filter((p) => num(p[0]) !== null && num(p[1]) !== null);
    const now = h('span', { class: 'chart-now muted small' });
    const head = h('div', { class: 'chart-head' }, h('b', null, title), now);
    const latest = () => { now.textContent = pts.length ? `latest ${fy(pts[pts.length - 1][1])}` : ''; };
    latest();
    if (pts.length < 2) {
      return h('div', { class: 'chart' }, head, h('div', { class: 'chart-empty muted small' },
        pts.length ? 'Only one sample so far.' : 'No samples in this period (one is recorded every sample_interval; 5 min by default).'));
    }
    const W = 600;
    const H = 90;
    const t0 = Math.min(x0, pts[0][0]);
    const t1 = Math.max(x1, pts[pts.length - 1][0]);
    const ymax = Math.max(...pts.map((p) => p[1]));
    const X = (t) => ((t - t0) / Math.max(1, t1 - t0)) * W;
    const Y = (v) => H - 2 - (v / (ymax || 1)) * (H - 6);
    const gaps = [];
    for (let i = 1; i < pts.length; i++) gaps.push(pts[i][0] - pts[i - 1][0]);
    const median = gaps.slice().sort((a, b) => a - b)[gaps.length >> 1] || 1;
    let line = '';
    let area = '';
    let segStart = 0;
    const closeArea = (from, to) => {
      area += `M${X(pts[from][0]).toFixed(1)},${H}`;
      for (let k = from; k <= to; k++) area += `L${X(pts[k][0]).toFixed(1)},${Y(pts[k][1]).toFixed(1)}`;
      area += `L${X(pts[to][0]).toFixed(1)},${H}Z`;
    };
    pts.forEach((p, i) => {
      const brk = i === 0 || p[0] - pts[i - 1][0] > median * 3;
      if (brk && i > 0) { closeArea(segStart, i - 1); segStart = i; }
      line += `${brk ? 'M' : 'L'}${X(p[0]).toFixed(1)},${Y(p[1]).toFixed(1)}`;
    });
    closeArea(segStart, pts.length - 1);
    const cursor = svg('line', { class: 'cursor', y1: 0, y2: H, x1: -10, x2: -10, 'vector-effect': 'non-scaling-stroke' });
    const plot = svg('svg', { viewBox: `0 0 ${W} ${H}`, preserveAspectRatio: 'none', class: 'plot', role: 'img', 'aria-label': title },
      svg('path', { class: 'area', d: area }),
      svg('path', { class: 'line', d: line, 'vector-effect': 'non-scaling-stroke' }),
      cursor);
    plot.addEventListener('mousemove', (e) => {
      const box = plot.getBoundingClientRect();
      const t = t0 + ((e.clientX - box.left) / Math.max(1, box.width)) * (t1 - t0);
      let best = pts[0];
      for (const p of pts) if (Math.abs(p[0] - t) < Math.abs(best[0] - t)) best = p;
      const x = X(best[0]).toFixed(1);
      cursor.setAttribute('x1', x);
      cursor.setAttribute('x2', x);
      now.textContent = `${absTime(best[0])}: ${fy(best[1])}`;
    });
    plot.addEventListener('mouseleave', () => {
      cursor.setAttribute('x1', -10);
      cursor.setAttribute('x2', -10);
      latest();
    });
    return h('div', { class: 'chart' }, head, plot,
      h('div', { class: 'chart-axis muted small' }, h('span', null, absTime(t0)), h('span', null, `max ${fy(ymax)}`), h('span', null, absTime(t1))));
  }

  function sampleCharts(samples, since) {
    const s = samples.filter((x) => isObj(x) && num(x.at_ms) !== null).sort((a, b) => a.at_ms - b.at_ms);
    const end = Date.now();
    // cpu_*_ms are cumulative process CPU times: the rate between samples is the CPU share.
    const cpu = [];
    for (let i = 1; i < s.length; i++) {
      const dt = s[i].at_ms - s[i - 1].at_ms;
      const dc = (num(s[i].cpu_user_ms) ?? 0) + (num(s[i].cpu_sys_ms) ?? 0) - (num(s[i - 1].cpu_user_ms) ?? 0) - (num(s[i - 1].cpu_sys_ms) ?? 0);
      if (dt > 0 && dc >= 0) cpu.push([s[i].at_ms, (dc / dt) * 100]); // dc < 0: the service restarted
    }
    const pct = (v) => `${v.toFixed(v < 10 ? 2 : 1)} %`;
    return [
      chart('CPU (user + system)', cpu, pct, since, end),
      chart('Memory (resident)', s.map((x) => [x.at_ms, x.rss_bytes]), fmtBytes, since, end),
      chart('Database file', s.map((x) => [x.at_ms, x.db_bytes]), fmtBytes, since, end),
      chart('Open files', s.map((x) => [x.at_ms, x.open_fds]), fmtNum, since, end),
    ];
  }

  function statsTable(rows) {
    rows = rows.filter(isObj).slice().sort((a, b) => (a.kind === b.kind
      ? str(a.key).localeCompare(str(b.key)) : a.kind === 'rule' ? -1 : 1));
    const trs = rows.map((r) => {
      const count = num(r.count) ?? 0;
      const fails = num(r.failures) ?? 0;
      const rate = count ? (fails / count) * 100 : null;
      const kind = r.kind === 'rule' ? 'rule' : 'trigger';
      return h('tr', null,
        h('td', null, h('span', { class: 'chip' }, kind)),
        h('td', null, h('a', { href: editHref(kind, str(r.key)) }, str(r.key))),
        h('td', { class: 'num' }, fmtNum(count)),
        h('td', { class: `num ${fails ? 'bad-text' : ''}` }, fmtNum(fails)),
        h('td', { class: `num ${fails ? 'bad-text' : ''}` }, rate === null ? '–' : `${rate.toFixed(rate && rate < 1 ? 2 : 1)} %`),
        h('td', { class: 'num' }, fmtDur(r.p50_ms)),
        h('td', { class: 'num' }, fmtDur(r.p95_ms)),
        h('td', { class: 'num' }, fmtDur(r.max_ms)),
        h('td', { class: 'num' }, fmtDur(r.mean_ms)),
        h('td', { class: 'num' }, kind === 'rule' ? fmtDur(r.mean_queue_ms) : dash()));
    });
    return [
      table(['Kind', 'Name', ['Count', 'num'], ['Failures', 'num'], ['Failure rate', 'num'], ['p50', 'num'], ['p95', 'num'],
        ['Max', 'num'], ['Mean', 'num'], ['Mean queue', 'num']], trs, 'No runs or probes in this period.'),
      h('p', { class: 'muted small' }, 'Rules count runs, triggers count probes. Whole hours; p50 and p95 are the upper bounds of log-scale buckets.'),
    ];
  }

  function perfView(params) {
    const RANGES = [['1h', 3600e3, '1 h'], ['24h', 86400e3, '24 h'], ['7d', 7 * 86400e3, '7 d']];
    const key = RANGES.some((r) => r[0] === params.get('range')) ? params.get('range') : '24h';
    const span = RANGES.find((r) => r[0] === key)[1];
    const statsEl = h('div', null, h('p', { class: 'muted' }, 'Loading…'));
    const chartsEl = h('div', { class: 'charts' });
    const dbEl = h('div');
    const refresh = refresher(async () => {
      const since = Date.now() - span;
      const [st, sm, ds] = await Promise.allSettled([api.stats({ since }), api.samples({ since, limit: 5000 }), api.status()]);
      fill(statsEl, ...(st.status === 'fulfilled' ? statsTable(st.value) : [errorBox(st.reason)]));
      fill(chartsEl, ...(sm.status === 'fulfilled' ? sampleCharts(sm.value, since) : [errorBox(sm.reason)]));
      if (ds.status === 'fulfilled') {
        const s = obj(ds.value.store);
        fill(dbEl, dbBar(s), kv([
          ['Path', s.path ? h('code', null, str(s.path)) : dash()],
          ['Records', `${fmtNum(s.runs)} runs · ${fmtNum(s.events)} events · ${fmtNum(s.probes)} probes`],
          ['Oldest record', when(s.oldest_ms)],
          ['Last trim', s.last_trim_ms ? when(s.last_trim_ms) : h('span', { class: 'muted' }, 'never')],
          ['Dropped records', h('span', { class: num(s.dropped_records) ? 'bad-text' : '' }, fmtNum(s.dropped_records ?? 0))],
        ]));
      } else {
        fill(dbEl, errorBox(ds.reason));
      }
    }, 10000);
    const el = h('div', { class: 'view' },
      h('div', { class: 'toolbar' }, h('h1', null, 'Performance'), h('span', { class: 'spacer' }),
        h('div', { class: 'seg', role: 'group', 'aria-label': 'Period' },
          RANGES.map(([k, , label]) => h('a', { href: `#/perf?range=${k}`, class: k === key ? 'on' : null }, label))),
        button('Refresh', () => refresh.now())),
      section('Rules and triggers', statsEl),
      section('Service', chartsEl),
      section('Database size vs cap', dbEl));
    return {
      el, nav: 'perf', title: 'Performance', start: refresh.now, destroy: refresh.cancel,
      live: (type) => { if (type !== 'step' && type !== 'fired' && type !== 'run_started') refresh(); },
    };
  }

  // ─────────────────────────────── routing ───────────────────────────────

  function simpleView(title, ...content) {
    return { el: h('div', { class: 'view' }, h('h1', null, title), ...content), nav: null, title };
  }

  function parseHash() {
    const raw = location.hash.replace(/^#/, '') || '/';
    const qi = raw.indexOf('?');
    const path = qi === -1 ? raw : raw.slice(0, qi);
    const params = new URLSearchParams(qi === -1 ? '' : raw.slice(qi + 1));
    const parts = path.split('/').filter(Boolean).map((p) => { try { return decodeURIComponent(p); } catch { return p; } });
    return { parts, params };
  }

  function viewFor() {
    const { parts, params } = parseHash();
    const [a, b, c] = parts;
    if (!a) return overviewView();
    if (a === 'edit' && KINDS[b] && c && parts.length === 3) return editorView(KINDS[b], c, params);
    if (a === 'new' && KINDS[b] && parts.length === 2) return editorView(KINDS[b], null, params);
    if (a === 'runs' && parts.length === 1) return runsView(params);
    if (a === 'runs' && parts.length === 2) return runDetailView(b);
    if (a === 'perf' && parts.length === 1) return perfView(params);
    return simpleView('Not found', h('p', null, 'No page at ', h('code', null, location.hash), '. ', h('a', { href: '#/' }, 'Overview')));
  }

  const main = document.getElementById('main');
  let view = null;
  let shownHash = location.hash;

  function show() {
    if (view && view.destroy) view.destroy();
    view = viewFor();
    shownHash = location.hash;
    main.replaceChildren(view.el);
    document.title = `${view.title} · firewhen`;
    for (const a of document.querySelectorAll('[data-nav]')) a.classList.toggle('on', a.dataset.nav === view.nav);
    window.scrollTo(0, 0);
    if (view.start) view.start();
  }

  window.addEventListener('hashchange', () => {
    if (location.hash === shownHash) return;
    if (view && view.dirty && view.dirty() && !confirm('Leave without saving your changes?')) {
      history.replaceState(null, '', shownHash || '#/');
      return;
    }
    show();
  });

  window.addEventListener('beforeunload', (e) => {
    if (view && view.dirty && view.dirty()) {
      e.preventDefault();
      e.returnValue = ''; // older browsers ask only when this is set
    }
  });

  // ─────────────────────────────── emergency stop ───────────────────────────────

  // The header's PAUSE / RESUME button, PAUSED badge and the banner, from DaemonStatus.paused:
  // read at load, after each click, on config_reloaded and after a reconnect. Hidden until known.
  const pause = (() => {
    const STOP = 'Pause (emergency stop): stops every trigger and soft-stops running rules (no new steps; running commands get TERM, then KILL after 2 s). Stays paused across restarts until you resume.';
    const RESUME = 'Resume: triggers wake and rules run again.';
    const badgeEl = document.getElementById('paused');
    const stopEl = document.getElementById('stop');
    const bannerEl = document.getElementById('pause-banner');
    let paused = null; // null until a status says
    let busy = false;
    const resumeEl = button('Resume', () => setPaused(false), 'primary', RESUME);
    fill(bannerEl, h('span', null, h('b', null, 'firewhen is paused: '),
      'nothing wakes or runs until you resume it, also after a restart.'), resumeEl);

    function render() {
      stopEl.hidden = paused === null;
      badgeEl.hidden = paused !== true;
      bannerEl.hidden = paused !== true;
      stopEl.textContent = paused ? 'RESUME' : 'PAUSE';
      stopEl.title = paused ? RESUME : STOP;
      stopEl.classList.toggle('resume', paused === true);
      stopEl.disabled = busy;
      resumeEl.disabled = busy;
    }

    function set(st) {
      if (typeof obj(st).paused === 'boolean') paused = app.paused = st.paused;
      render();
    }

    // A status that fails (signed out, service down) keeps the last known state; the page says why.
    async function read() {
      try { set(await api.status()); } catch { /* see above */ }
    }

    async function setPaused(p) {
      if (busy) return;
      busy = true;
      render();
      try {
        await api.settings({ paused: p });
      } catch (e) {
        flash(`Not ${p ? 'paused' : 'resumed'}: ${errorLine(e)}`, 'bad');
      }
      await read();
      busy = false;
      render();
    }

    stopEl.addEventListener('click', () => setPaused(paused !== true));
    return { check: refresher(read, 500) };
  })();

  // ─────────────────────────────── live connection ───────────────────────────────

  const liveEl = document.getElementById('live');
  let connected = false;
  let wasConnected = false;
  let lostConnection = false;

  // While connected: `live`, or `update ready` (a link that reloads) once the service runs
  // another build than the one this page came from.
  function renderLive() {
    const update = connected && build.loaded && build.now && build.now !== build.loaded;
    liveEl.classList.toggle('on', connected && !update);
    liveEl.classList.toggle('update', Boolean(update));
    if (update) {
      fill(liveEl, h('a', {
        href: location.href,
        title: `The service now runs another build (${build.loaded.slice(0, 8)} → ${build.now.slice(0, 8)}). Click to reload this page.`,
        onclick: (e) => { e.preventDefault(); location.reload(); },
      }, 'update ready'));
    } else {
      liveEl.textContent = connected ? 'live' : wasConnected ? 'reconnecting…' : 'connecting…';
    }
  }
  api.stream(
    (type, d) => {
      if (type === 'config_reloaded') {
        app.listing = null;
        pause.check();
      }
      if (view && view.live) view.live(type, d);
    },
    (up) => {
      connected = up;
      renderLive();
      if (connected) {
        // Whatever happened while disconnected was missed: refresh the page once.
        if (lostConnection) {
          pause.check();
          if (view && view.live) view.live('reconnected', {});
        }
        wasConnected = true;
        lostConnection = false;
      } else if (wasConnected) {
        lostConnection = true;
      }
    });

  pause.check.now();
  show();
})();
