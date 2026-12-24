/* Переглядач адмінки: графіки, адреси, історія й знімки кожного джерела.
   Чистий JS, без збирання. Спільні функції графіка, часу та пошукових
   списків — у common.js. */
"use strict";

const api = {
  // Порожня база — запити на той самий origin. Якщо сторінку відкрито з диска
  // (file://), звертаємося до локального сервісу; базу можна змінити через
  // ?api=http://host:port, і вона запам’ятовується для інших сторінок.
  base: (() => {
    if (location.protocol === "file:") {
      const fromQuery = new URLSearchParams(location.search).get("api");
      let saved = null;
      try {
        saved = localStorage.getItem("dtek_api");
        if (fromQuery) localStorage.setItem("dtek_api", fromQuery);
      } catch { /* сховище недоступне */ }
      return (fromQuery || saved || "http://127.0.0.1:8000").replace(/\/$/, "");
    }
    return "";
  })(),
  get: (path, params) => `${api.base}${path}` + qs(params),
};

const $ = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];

const state = {
  source: null,
  sources: [],
  controller: new AbortController(),
  status: null,
  groups: [],
  groupNames: new Map(),
  snapshot: null,
  todayCache: null,
  weekCache: new Map(),
  refreshing: false,
  streetsOffset: 0,
  streetsQuery: null,
  streetsRequest: 0,
  streetsLoading: false,
  rawTab: "summary",
  rawSnapshots: [],
  rawSnapshot: null,
  addressSupported: null,
  settlementRequired: false,
  addressStreets: [],
  addressStreetOptional: false,
  addressCatalogRequest: 0,
  addressStreetRequest: 0,
  addressBuildingRequest: 0,
  addressBuildingsStreet: null,
  addressBusy: false,
  subscriptions: [],
  subscriptionId: null,
  subscriptionsRequest: 0,
  subscriptionDetailRequest: 0,
  detailSignature: null,
  logsRequest: 0,
  proxyRequired: false,
  proxyHubEnvManaged: false,
  workersTimer: null,
  workersRequest: 0,
  sweep: null,
  sweepError: null,
  sweepRequest: 0,
  sweepBusy: null,
  sweepTimer: null,
  sweepDirty: { all: false, missing: false },
  sweepGroupDirty: false,
  sweepPainted: { all: "", missing: "", allErrors: "", missingErrors: "", sources: "", summary: "", provider: "" },
};

const SECTION_LABEL = {
  preset_schedule: "Тижневий графік",
  fact_schedule: "Фактичний графік",
  messages: "Повідомлення",
  flags: "Прапорці",
  meta: "Початковий знімок",
};

const FLAG_LABEL = {
  showCurOutage: "Поточні відключення",
  showCurSchedule: "Поточний графік",
  showTableSchedule: "Таблиця графіка",
  showTablePlan: "Плановий графік",
  showTableFact: "Фактичний графік",
  showUserGroup: "Черга користувача",
  currentWeekDayIndex: "Поточний день тижня",
};

const FETCHER_LABEL = { browser: "браузер", http: "HTTP", "browser->http": "браузер → HTTP" };

const CHANGE_LABEL = {
  baseline: "перший знімок",
  hour_changed: "проміжок змінено",
  group_added: "чергу додано",
  group_removed: "чергу видалено",
  messages_changed: "повідомлення змінено",
  flag_changed: "прапорець змінено",
};

/* Колір позначки події в історії адреси. */
const EVENT_TONE = {
  baseline: "muted",
  outage_started: "danger",
  outage_ended: "ok",
  outage_status_unknown: "warn",
  outage_reason_changed: "warn",
  outage_start_time_changed: "warn",
  restoration_time_changed: "warn",
  group_changed: "accent",
  line_added: "accent",
  line_removed: "accent",
  schedule_changed: "accent",
  information_updated: "muted",
};

const ICONS = {
  outage: '<svg viewBox="0 0 20 20" aria-hidden="true"><path d="M11 2 4 11h5l-1 7 7-9h-5z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><path d="M3 3l14 14" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>',
  info: '<svg viewBox="0 0 20 20" aria-hidden="true"><circle cx="10" cy="10" r="7.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M10 9v5M10 6.2v.1" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/></svg>',
  unknown: '<svg viewBox="0 0 20 20" aria-hidden="true"><circle cx="10" cy="10" r="7.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M7.8 7.8a2.3 2.3 0 1 1 3.2 2.1c-.6.3-1 .8-1 1.5v.3M10 14.2v.1" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>',
};

function qs(params) {
  if (!params) return "";
  const clean = Object.entries(params).filter(([key, v]) => v != null && (v !== "" || key === "street"));
  if (!clean.length) return "";
  return "?" + new URLSearchParams(clean).toString();
}

function plural(count, forms) {
  const n = Math.abs(count) % 100, last = n % 10;
  if (n > 10 && n < 20) return forms[2];
  if (last === 1) return forms[0];
  if (last >= 2 && last <= 4) return forms[1];
  return forms[2];
}

function entityLabel(value) {
  return Object.hasOwn(FLAG_LABEL, value) ? FLAG_LABEL[value] : queueLabel(value);
}

function groupName(code) {
  return state.groupNames.get(code) || entityLabel(code);
}

function slotRange(key) {
  const preset = state.snapshot?.preset || {};
  return scheduleWindow(key, preset.time_zone || {}, preset.slot_minutes || 60).range;
}

/* «1791406800/GPV1.2/8» → «8 жовт. · Черга 1.2 · 07:00–08:00». */
function changeEntityLabel(change) {
  const entity = change.entity || "";
  const parts = entity.split("/");
  if (change.section === "preset_schedule" && parts.length === 3) {
    const [group, day, slot] = parts;
    return [groupName(group), DAY_LABELS[Number(day)] || day, slotRange(slot)].join(" · ");
  }
  if (change.section === "fact_schedule" && parts.length === 3) {
    const [ts, group, slot] = parts;
    const seconds = Number(ts);
    const date = Number.isFinite(seconds)
      ? new Date(seconds * 1000).toLocaleDateString("uk-UA", { timeZone: KYIV_TZ, day: "numeric", month: "short" })
      : ts;
    return [date, groupName(group), slotRange(slot)].join(" · ");
  }
  return entityLabel(entity) || "—";
}

function statusTone(value) {
  const halves = STATUS_HALVES[value];
  if (!halves) return "";
  if (halves[0] === halves[1]) return halves[0] === "on" ? "on" : halves[0] === "off" ? "off" : "maybe";
  return halves.includes("off") ? "half" : "maybe";
}

function statusTag(value) {
  return `<span class="tag tag--st-${statusTone(value)}">${esc(statusLabel(value))}</span>`;
}

function prettyValue(text) {
  try {
    return JSON.stringify(JSON.parse(text), null, 2);
  } catch {
    return text;
  }
}

/* Значення «було / стало»: статуси кольором, довгий JSON — під спойлером. */
function changeValue(value) {
  if (value == null || value === "") return '<span class="tag tag--empty">—</span>';
  if (Object.hasOwn(STATUS_HALVES, value)) return statusTag(value);
  if (value === "true" || value === "false") return `<span class="tag">${STATUS_LABEL[value]}</span>`;
  const text = String(value);
  if (text.length > 80) {
    return `<details class="value-details"><summary>${esc(text.slice(0, 60))}…</summary><pre class="code">${esc(prettyValue(text))}</pre></details>`;
  }
  return `<span class="tag">${esc(text)}</span>`;
}

async function getJSON(path, params, options = {}) {
  const controller = state.controller;
  try {
    const res = await fetch(api.get(path, { ...params, source: state.source }), {
      ...options,
      headers: { Accept: "application/json", ...options.headers }, signal: controller.signal,
    });
    if (!res.ok) {
      // Сесія адмінки завершилася: сторінка вже йде на форму входу, тож
      // виклики завершуються мовчки, як після зміни джерела.
      if (isAdminAuthError(res) && redirectToAdminLogin()) {
        const error = new Error("Потрібен вхід адміністратора");
        error.name = "AbortError";
        throw error;
      }
      let detail = `HTTP ${res.status}`;
      try {
        const value = (await res.json()).detail;
        if (value) detail = typeof value === "string" ? value : "Перевірте правильність введеної адреси";
      } catch { /* не JSON */ }
      if ([502, 504, 520, 521, 522, 523, 524].includes(res.status)
        && (detail === `HTTP ${res.status}` || /^The origin web server returned an invalid or incomplete response to Cloudflare\b/i.test(detail))) {
        detail = `Сервер тимчасово не відповідає (HTTP ${res.status}). Спробуйте пізніше.`;
      }
      throw new Error(detail);
    }
    const data = await res.json();
    if (controller !== state.controller) throw new Error("Джерело змінилося");
    return data;
  } catch (err) {
    if (controller !== state.controller) {
      const error = new Error("Джерело змінилося");
      error.name = "AbortError";
      throw error;
    }
    throw err;
  }
}

function toast(message, isError = false) {
  const box = $("#toast");
  box.textContent = message;
  box.className = isError ? "toast is-error" : "toast";
  box.hidden = false;
  clearTimeout(box._t);
  box._t = setTimeout(() => { box.hidden = true; }, 4000);
}

function storedValue(key) {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function storeValue(key, value) {
  try {
    if (value) localStorage.setItem(key, value);
    else localStorage.removeItem(key);
  } catch { /* сховище недоступне */ }
}

/* Публічна сторінка з тим самим джерелом. */
function publicPageURL() {
  return state.source ? `./?${new URLSearchParams({ source: state.source })}` : "./";
}

/* Посилання на клієнтську сторінку з тими самими джерелом і базою API. */
function clientPageURL(params = {}) {
  const query = new URLSearchParams({ source: state.source || "", ...params });
  if (api.base) query.set("api", api.base);
  for (const [key, value] of [...query]) if (value === "" && key !== "street") query.delete(key);
  return `client.html?${query}`;
}

/* ---------- вкладки ---------- */

const TABS = ["today", "addresses", "week", "streets", "sweep", "changes", "raw", "proxy", "workers", "logs"];

function activeTab() {
  return $(".tab.is-active[data-tab]")?.dataset.tab || "today";
}

function showTab(tab, { focus = false, load = true } = {}) {
  if (!TABS.includes(tab)) tab = "today";
  for (const button of $$("#tabs .tab")) {
    const active = button.dataset.tab === tab;
    button.classList.toggle("is-active", active);
    button.setAttribute("aria-selected", String(active));
    button.tabIndex = active ? 0 : -1;
    if (active && focus) button.focus();
  }
  for (const panel of $$(".panel")) panel.classList.toggle("is-active", panel.dataset.panel === tab);
  if (tab !== "workers") {
    clearTimeout(state.workersTimer);
    state.workersTimer = null;
  }
  if (location.hash.slice(1) !== tab) {
    try { history.replaceState(null, "", `${location.pathname}${location.search}#${tab}`); } catch { /* file:// */ }
  }
  if (load) LOADERS[tab]?.();
}

function initTabs() {
  $("#tabs").addEventListener("click", (e) => {
    const btn = e.target.closest(".tab");
    if (btn) showTab(btn.dataset.tab);
  });
  $("#tabs").addEventListener("keydown", (e) => {
    const current = e.target.closest(".tab");
    if (!current || !["ArrowLeft", "ArrowRight", "Home", "End"].includes(e.key)) return;
    e.preventDefault();
    const buttons = $$("#tabs .tab");
    const index = buttons.indexOf(current);
    const next = e.key === "Home" ? 0 : e.key === "End" ? buttons.length - 1
      : (index + (e.key === "ArrowRight" ? 1 : -1) + buttons.length) % buttons.length;
    showTab(buttons[next].dataset.tab, { focus: true });
  });
  window.addEventListener("hashchange", () => {
    const tab = location.hash.slice(1);
    if (TABS.includes(tab) && tab !== activeTab()) showTab(tab);
  });
  const initial = location.hash.slice(1);
  if (TABS.includes(initial)) showTab(initial, { load: false });
}

const LOADERS = {
  today: loadToday,
  addresses: loadAddresses,
  week: loadWeek,
  streets: loadStreets,
  sweep: loadSweep,
  changes: loadChanges,
  raw: loadRaw,
  proxy: loadProxy,
  workers: loadWorkers,
  logs: loadProviderLogs,
};

/* ---------- підписки на конкретні адреси ---------- */

function setAddressHint(text, isError = false) {
  const hint = $("#addressFormHint");
  hint.textContent = text;
  hint.className = isError ? "address-form__hint is-error" : "address-form__hint";
}

function resetAddresses() {
  state.addressBusy = false;
  state.addressSupported = null;
  state.settlementRequired = false;
  state.addressStreets = [];
  state.addressStreetOptional = false;
  state.addressCatalogRequest += 1;
  state.addressStreetRequest += 1;
  state.addressBuildingRequest += 1;
  state.addressBuildingsStreet = null;
  state.subscriptionsRequest += 1;
  state.subscriptionDetailRequest += 1;
  state.subscriptions = [];
  state.subscriptionId = null;
  state.detailSignature = null;
  $("#addressForm").hidden = true;
  $("#addressForm").reset();
  $("#addressSettlement").innerHTML = '<option value="">Оберіть населений пункт</option>';
  $("#addressStreetOptions").innerHTML = "";
  $("#addressStreet").disabled = true;
  $("#addressStreet").required = true;
  $("#addressStreet").placeholder = "Почніть вводити назву вулиці…";
  $("#addressBuilding").innerHTML = '<option value="">Спочатку оберіть вулицю</option>';
  $("#addressBuilding").disabled = true;
  $("#addressAdd").disabled = false;
  $("#addressAdd").textContent = "Додати підписку";
  setAddressHint("");
  $("#addressesNotice").textContent = "Завантаження…";
  $("#addressStreet")._combo?.setLoading(false);
  $("#subscriptionsEmpty").textContent = "";
  $("#subscriptionList").innerHTML = "";
  $("#subscriptionDetail").innerHTML = "";
}

async function loadAddresses() {
  const request = ++state.addressCatalogRequest;
  try {
    const catalog = await getJSON("/api/v1/address/settlements");
    if (request !== state.addressCatalogRequest) return;
    const wasUnknown = state.addressSupported === null;
    state.addressSupported = catalog.supported !== false;
    state.settlementRequired = !!catalog.required;
    $("#addressForm").hidden = !state.addressSupported;
    const card = $("#addressFormCard");
    if (card) card.hidden = !state.addressSupported;
    if (!state.addressSupported) {
      const source = state.sources.find((item) => item.id === state.source);
      const url = safeHttpURL(source?.url);
      const reason = String(catalog.unsupported_reason || "").trim();
      $("#addressesNotice").innerHTML = "Підписки на адреси для цього постачальника поки недоступні."
        + (reason ? ` ${esc(reason.replace(/\.?$/, "."))}` : "")
        + (url ? ` <a class="source-link" href="${esc(url)}" target="_blank" rel="noopener noreferrer">Перевірити адресу на сайті постачальника</a>` : "");
      $("#subscriptionList").innerHTML = "";
      $("#subscriptionDetail").innerHTML = "";
      $("#subscriptionsEmpty").textContent = "";
      return;
    }
    $("#addressesNotice").textContent = "Відстежуйте черги, графіки кожної лінії живлення та повідомлення про відключення для своїх будинків. Адреси зберігаються на цьому сервісі.";
    $("#addressSettlementField").hidden = !state.settlementRequired;
    $("#addressSettlement").required = state.settlementRequired;
    const settlement = $("#addressSettlement").value;
    $("#addressSettlement").innerHTML = '<option value="">Оберіть населений пункт</option>'
      + (catalog.settlements || []).map((name) => `<option value="${esc(name)}">${esc(name)}</option>`).join("");
    $("#addressSettlement").value = settlement;
    $("#addressStreet").disabled = state.addressStreetOptional || (state.settlementRequired && !settlement);
    if (wasUnknown && !state.settlementRequired) await loadAddressStreets();
    if (request !== state.addressCatalogRequest) return;
    await loadSubscriptions();
  } catch (err) {
    if (err.name === "AbortError" || request !== state.addressCatalogRequest) return;
    $("#addressesNotice").textContent = `Не вдалося завантажити адреси: ${err.message}`;
  }
}

function clearAddressBuildings() {
  state.addressBuildingRequest += 1;
  state.addressBuildingsStreet = null;
  $("#addressBuilding").disabled = true;
  $("#addressBuilding").innerHTML = '<option value="">Спочатку оберіть вулицю</option>';
  setAddressHint("");
}

async function loadAddressStreets() {
  const request = ++state.addressStreetRequest;
  const settlement = $("#addressSettlement").value;
  const q = $("#addressStreet").value.trim();
  if (state.settlementRequired && !settlement) {
    $("#addressStreet")._combo?.setLoading(false);
    return;
  }
  $("#addressStreet")._combo?.setLoading(true);
  try {
    const data = await getJSON("/api/v1/address/streets", { settlement, q });
    if (request !== state.addressStreetRequest || settlement !== $("#addressSettlement").value || q !== $("#addressStreet").value.trim()) return;
    state.addressStreets = data.streets || [];
    state.addressStreetOptional = !!data.street_optional && !!settlement;
    $("#addressStreet").required = !state.addressStreetOptional;
    $("#addressStreet").disabled = state.addressStreetOptional || (state.settlementRequired && !settlement);
    $("#addressStreet").placeholder = state.addressStreetOptional ? "Без назви вулиці" : "Почніть вводити назву вулиці…";
    if (state.addressStreetOptional) $("#addressStreet").value = "";
    $("#addressStreetOptions").innerHTML = state.addressStreets.map((name) => `<option value="${esc(name)}"></option>`).join("");
    $("#addressStreet")._combo?.setLoading(false);
    if (state.addressStreetOptional) {
      if (state.addressBuildingsStreet !== `${settlement}\n`) await loadAddressBuildings();
      return;
    }
    if (q && state.addressStreets.includes(q) && state.addressBuildingsStreet !== `${settlement}\n${q}`) await loadAddressBuildings();
    else if (q && !state.addressStreets.length) setAddressHint("Вулицю не знайдено. Перевірте назву або оберіть інший населений пункт.", true);
  } catch (err) {
    if (err.name === "AbortError" || request !== state.addressStreetRequest) return;
    setAddressHint(`Не вдалося завантажити вулиці: ${err.message}`, true);
  } finally {
    if (request === state.addressStreetRequest) $("#addressStreet")._combo?.setLoading(false);
  }
}

async function loadAddressBuildings() {
  const settlement = $("#addressSettlement").value;
  const street = $("#addressStreet").value.trim();
  if ((!street && !state.addressStreetOptional) || (state.settlementRequired && !settlement)) return;
  const key = `${settlement}\n${street}`;
  if (state.addressBuildingsStreet === key) return;
  const request = ++state.addressBuildingRequest;
  state.addressBuildingsStreet = key;
  $("#addressBuilding").disabled = true;
  $("#addressBuilding").innerHTML = '<option value="">Завантаження будинків…</option>';
  setAddressHint("Отримуємо будинки від постачальника. Це може тривати кілька секунд…");
  try {
    const data = await getJSON("/api/v1/address/buildings", { settlement, street });
    if (request !== state.addressBuildingRequest || key !== `${$("#addressSettlement").value}\n${$("#addressStreet").value.trim()}`) return;
    const buildings = sortBuildings(data.buildings || []);
    $("#addressBuilding").innerHTML = '<option value="">Оберіть будинок</option>'
      + buildings.map((number) => `<option value="${esc(number)}">${esc(buildingLabel(number))}</option>`).join("");
    $("#addressBuilding").disabled = !buildings.length;
    setAddressHint(buildings.length
      ? `Знайдено будинків: ${buildings.length}${data.source_update ? ` · інформація постачальника: ${data.source_update}` : ""}`
      : "Постачальник не повернув будинків для цієї вулиці. Перевірте її назву.", !buildings.length);
    // Користувач щойно обрав вулицю — одразу пропонуємо список будинків.
    if (buildings.length && typeof document.activeElement !== "undefined" && document.activeElement === $("#addressStreet")) {
      $("#addressBuilding")._combo?.focus();
    }
  } catch (err) {
    if (err.name === "AbortError" || request !== state.addressBuildingRequest) return;
    state.addressBuildingsStreet = null;
    $("#addressBuilding").innerHTML = '<option value="">Не вдалося отримати будинки</option>';
    setAddressHint(`Помилка: ${err.message}. Оберіть вулицю повторно.`, true);
  }
}

function subscriptionAddress(subscription) {
  return [subscription.settlement, subscription.street, buildingLabel(subscription.building)].filter(Boolean).join(", ");
}

function addressUpdate(subscription, poll = "idle") {
  const checked = subscription.last_checked_at || subscription.last_checked;
  const age = checked ? `Оновлено ${fmtAgo(checked)}` : "";
  if (poll === "running") return { dot: "is-load", text: "Перевіряємо адресу" };
  if (!subscription.enabled && poll !== "queued") return { dot: "", text: "На паузі" };
  if (subscription.update_status === "provider_backoff") {
    const operator = state.source?.startsWith("dtek-") ? "ДТЕК" : "Постачальник";
    return { dot: "is-wait", text: `${operator} тимчасово недоступний. Перевірку продовжимо автоматично` };
  }
  if (poll === "queued" || subscription.update_status === "provider_queue") {
    return { dot: "is-wait", text: "У черзі на оновлення" };
  }
  if (subscription.last_error) return { dot: "is-err", text: "Не вдалося отримати дані цієї адреси" };
  return age ? { dot: "is-ok", text: age } : { dot: "is-wait", text: "Очікуємо першої перевірки" };
}

function renderSubscriptionList() {
  $("#subscriptionList").innerHTML = state.subscriptions.map((subscription) => {
    const checked = subscription.last_checked_at || subscription.last_checked;
    const { dot, text } = addressUpdate(subscription);
    return `<button type="button" class="subscription-item${subscription.id === state.subscriptionId ? " is-selected" : ""}" data-subscription="${esc(subscription.id)}" aria-pressed="${subscription.id === state.subscriptionId}">
      <span class="status-dot ${dot}" aria-hidden="true"></span>
      <span class="subscription-item__title">${esc(subscription.label || subscriptionAddress(subscription))}</span>
      ${subscription.label ? `<span class="subscription-item__meta">${esc(subscriptionAddress(subscription))}</span>` : ""}
      <span class="subscription-item__meta${dot === "is-err" ? " is-error" : ""}">${esc(text)}${checked && dot !== "is-ok" ? ` · дані за ${esc(fmtTime(checked))}` : ""}</span>
    </button>`;
  }).join("");
  $("#subscriptionsEmpty").textContent = state.subscriptions.length ? "" : "Підписок ще немає. Оберіть адресу та натисніть «Додати підписку».";
}

async function loadSubscriptions(selectId = null) {
  const request = ++state.subscriptionsRequest;
  try {
    const data = await getJSON("/api/v1/subscriptions");
    if (request !== state.subscriptionsRequest) return;
    state.subscriptions = data.subscriptions || [];
    const preferred = selectId ?? state.subscriptionId;
    const selected = state.subscriptions.find((item) => item.id === preferred) || state.subscriptions[0];
    state.subscriptionId = selected?.id ?? null;
    renderSubscriptionList();
    if (selected) await selectSubscription(selected.id);
    else {
      state.subscriptionDetailRequest += 1;
      state.detailSignature = null;
      $("#subscriptionDetail").innerHTML = "";
    }
  } catch (err) {
    if (err.name === "AbortError" || request !== state.subscriptionsRequest) return;
    $("#subscriptionsEmpty").textContent = `Не вдалося завантажити підписки: ${err.message}`;
  }
}

function detailSignature(detail, history) {
  const subscription = detail.subscription || {};
  const presence = detail.catalog_presence || {};
  const current = detail.snapshot?.state || {};
  const scheduleStatus = current.schedule_status || {};
  const scheduleDays = (current.lines || []).map((line) => [line.id,
    Object.entries(line.schedule?.days || {}).sort(([a], [b]) => a.localeCompare(b))
      .map(([key, day]) => [key, day.date ?? null, day.label ?? null])]);
  return JSON.stringify([detail.snapshot?.id ?? null, subscription.last_checked_at ?? null, subscription.enabled,
    subscription.last_error ?? null, subscription.label ?? null, history.events?.[0]?.id ?? history.events?.length ?? 0,
    presence.status ?? null, detail.poll_status ?? "idle", subscription.update_status, detail.snapshot?.is_stale,
    [scheduleStatus.availability ?? null, scheduleStatus.reason ?? null, scheduleStatus.message ?? null], scheduleDays]);
}

function catalogPresenceNote(presence) {
  return presence?.status === "missing"
    ? "Вулиці немає в останньому довіднику ДТЕК. Вашу підписку та останні отримані дані збережено."
    : "";
}

/* Повторне відображення без втрати відкритих розділів <details>. */
function paintSubscriptionDetail(detail, history) {
  const box = $("#subscriptionDetail");
  const open = box.querySelectorAll ? [...box.querySelectorAll("details[open][data-key]")].map((item) => item.dataset.key) : [];
  box.innerHTML = renderSubscriptionDetail(detail, history);
  for (const key of open) box.querySelector(`details[data-key="${CSS.escape(key)}"]`)?.setAttribute("open", "");
  state.detailSignature = detailSignature(detail, history);
  revealNow(box);
}

async function selectSubscription(id) {
  const request = ++state.subscriptionDetailRequest;
  state.subscriptionId = id;
  state.detailSignature = null;
  renderSubscriptionList();
  $("#subscriptionDetail").innerHTML = '<p class="muted">Завантаження адреси…</p>';
  try {
    const [detail, history] = await Promise.all([
      getJSON(`/api/v1/subscriptions/${encodeURIComponent(id)}`),
      getJSON(`/api/v1/subscriptions/${encodeURIComponent(id)}/history`, { limit: 100 }),
    ]);
    if (request !== state.subscriptionDetailRequest || state.subscriptionId !== id) return;
    paintSubscriptionDetail(detail, history);
  } catch (err) {
    if (err.name === "AbortError" || request !== state.subscriptionDetailRequest) return;
    $("#subscriptionDetail").innerHTML = `<p class="address-error">Не вдалося завантажити адресу: ${esc(err.message)}</p>`;
  }
}

/* Тихе оновлення відкритої адреси: перемальовуємо лише після нових даних. */
async function refreshAddressDetail({ force = false } = {}) {
  if (state.addressBusy || !state.addressSupported) return;
  const listRequest = state.subscriptionsRequest;
  try {
    const data = await getJSON("/api/v1/subscriptions");
    if (listRequest === state.subscriptionsRequest && !state.addressBusy) {
      state.subscriptions = data.subscriptions || [];
      renderSubscriptionList();
    }
  } catch { return; }
  const id = state.subscriptionId;
  if (id == null || !state.subscriptions.some((item) => item.id === id)) return;
  const request = state.subscriptionDetailRequest;
  try {
    const [detail, history] = await Promise.all([
      getJSON(`/api/v1/subscriptions/${encodeURIComponent(id)}`),
      getJSON(`/api/v1/subscriptions/${encodeURIComponent(id)}/history`, { limit: 100 }),
    ]);
    if (request !== state.subscriptionDetailRequest || state.subscriptionId !== id || state.addressBusy) return;
    if (force || detailSignature(detail, history) !== state.detailSignature) paintSubscriptionDetail(detail, history);
  } catch { /* наступна спроба — за 30 с */ }
}

function renderAddressLine(line) {
  const schedule = line.schedule || {};
  const windows = schedule.time_zone || {};
  const slotMinutes = schedule.slot_minutes || 60;
  const now = kyivNow();
  const days = Object.values(schedule.days || {}).sort((a, b) => String(a.date).localeCompare(String(b.date)));
  const daily = renderScheduleGrid(days.map((day) => ({
    label: dayLabel(day.label) || fmtDate(day.date),
    secondary: day.label ? fmtDayMonth(day.date) : "",
    hours: day.hours,
    current: day.date === now.date,
    nowMinute: day.date === now.date ? now.minutes : null,
  })), windows, slotMinutes, "День");
  const weekly = renderScheduleGrid(Object.entries(schedule.weekly || {}).sort(([a], [b]) => Number(a) - Number(b))
    .map(([day, hours]) => ({ label: DAY_NAMES[day] || day, hours, current: Number(day) === now.weekday })), windows, slotMinutes, "День");
  const types = renderLegendItems(schedule.time_type);
  const queue = line.group
    ? `<span class="badge badge--accent">${esc(line.group_name || line.group)}</span>${line.group_name && line.group_name !== line.group ? `<span class="muted small">${esc(line.group)}</span>` : ""}`
    : '<span class="muted small">Постачальник не визначив чергу для цієї лінії</span>';
  return `<section class="card address-line">
    <div class="address-line__head"><h4>${esc(line.label || `Лінія ${line.id}`)}</h4>${queue}</div>
    ${renderOutlook(scheduleOutlook(days, windows, slotMinutes, now), now)}
    ${daily || '<p class="muted">Фактичний графік цієї лінії не опубліковано.</p>'}
    ${weekly ? `<details data-key="weekly-${esc(line.id)}"><summary>Тижневий графік цієї лінії</summary>${weekly}</details>` : ""}
    ${types ? `<div class="legend legend--below">${types}</div>` : ""}
  </section>`;
}

/* Поспіль технічні оновлення згортаються в один рядок історії. */
function renderAddressHistory(events) {
  const items = [];
  for (const event of events) {
    const last = items[items.length - 1];
    if (event.kind === "information_updated" && last?.technical) last.events.push(event);
    else items.push(event.kind === "information_updated" ? { technical: true, events: [event] } : { event });
  }
  return `<ol class="timeline">${items.map((item) => {
    if (!item.technical) {
      const tone = EVENT_TONE[item.event.kind] || "accent";
      return `<li class="timeline__item timeline__item--${tone}"><span>${esc(item.event.message)}</span><time>${esc(fmtTime(item.event.observed_at))}</time></li>`;
    }
    const newest = item.events[0], oldest = item.events[item.events.length - 1];
    const count = item.events.length;
    const text = count === 1 ? newest.message
      : `Постачальник ${count} ${plural(count, ["раз", "рази", "разів"])} оновив інформацію про адресу без змін черги, графіка чи відключення.`;
    const when = count === 1 ? fmtTime(newest.observed_at) : `${fmtTime(oldest.observed_at)} — ${fmtTime(newest.observed_at)}`;
    return `<li class="timeline__item timeline__item--muted"><span>${esc(text)}</span><time>${esc(when)}</time></li>`;
  }).join("")}</ol>`;
}

function renderSubscriptionDetail(detail, history) {
  const subscription = detail.subscription;
  const snapshot = detail.snapshot;
  const address = subscriptionAddress(subscription);
  const current = snapshot?.state || {};
  const outage = current.outage || {};
  const reported = outage.reported === true;
  const heading = reported ? "За цією адресою постачальник повідомляє про відсутність електроенергії"
    : outage.reported === false ? "Постачальник не повідомляє про поточне відключення"
      : snapshot ? "Постачальник не надав підтвердженого статусу поточного відключення"
        : "Інформацію про поточне відключення ще не отримано";
  // Причину й час показуємо лише для повідомленого (або непідтвердженого, але описаного) відключення.
  const described = !!(outage.sub_type || outage.start_text || outage.end_text || outage.start_at || outage.end_at);
  const facts = reported || (outage.reported == null && described);
  const reason = facts ? (outage.reason || outage.sub_type) : null;
  const start = facts ? (outage.start_text || (outage.start_at ? fmtTime(outage.start_at) : null)) : null;
  const end = facts ? (outage.end_text || (outage.end_at ? fmtTime(outage.end_at) : null)) : null;
  const tone = reported ? " is-outage" : outage.reported === false ? "" : " is-unknown";
  const events = history.events || [];
  const checked = subscription.last_checked_at || subscription.last_checked;
  const catalogNote = catalogPresenceNote(detail.catalog_presence);
  const update = addressUpdate(subscription, detail.poll_status);
  const pollPending = detail.poll_status === "queued" || detail.poll_status === "running";
  const pollLabel = detail.poll_status === "queued" ? "Перевірка в черзі…" : detail.poll_status === "running" ? "Перевіряємо…" : "Перевірити зараз";
  const clientParams = { settlement: subscription.settlement || "", street: subscription.street, building: subscription.building };
  return `<div class="subscription-detail">
    <div class="subscription-detail__head">
      <div>
        <h3>${esc(subscription.label || address)}</h3>${subscription.label ? `<span class="muted">${esc(address)}</span>` : ""}
        <p class="subscription-detail__meta">
          <span class="badge ${subscription.enabled ? "badge--ok" : ""}">${subscription.enabled ? "Відстежується автоматично" : "Відстеження призупинено"}</span>
          <span>${checked ? `Оновлено ${esc(fmtAgo(checked))} · ${esc(fmtTime(checked))}` : "Ще немає оновлень"}</span>
        </p>
      </div>
      <div class="subscription-actions">
        <button class="btn btn--sm btn--primary" type="button" data-address-action="poll" data-id="${esc(subscription.id)}"${pollPending ? " disabled" : ""}>${pollLabel}</button>
        <button class="btn btn--sm" type="button" data-address-action="toggle" data-id="${esc(subscription.id)}">${subscription.enabled ? "Призупинити" : "Відновити"}</button>
        <a class="btn btn--sm" href="${esc(clientPageURL(clientParams))}">API адреси</a>
        <button class="btn btn--sm btn--danger" type="button" data-address-action="archive" data-id="${esc(subscription.id)}">Архівувати</button>
      </div>
    </div>
    ${update.dot && update.dot !== "is-ok" ? `<p class="alert alert--${update.dot === "is-err" ? "danger" : "info"}" role="status">${esc(update.text)}.${snapshot ? " Показано збережені дані." : ""}</p>` : ""}
    ${update.dot === "is-err" ? `<details class="small"><summary>Деталі помилки</summary>${esc(subscription.last_error)}</details>` : ""}
    ${catalogNote ? `<p class="alert alert--info" data-catalog-presence="${esc(detail.catalog_presence.status)}">${esc(catalogNote)}</p>` : ""}
    ${snapshot?.is_stale && (!update.dot || update.dot === "is-ok") ? '<p class="alert alert--warn">Дані можуть бути застарілими. Перевірте дату останнього оновлення.</p>' : ""}
    ${current.address_available === false ? '<p class="alert alert--danger">Постачальник не повернув даних про цей будинок. Раніше збережену інформацію можна переглянути в історії.</p>' : ""}
    ${current.building_scope === "street" ? '<p class="alert alert--info">Постачальник надав спільні дані для всієї вулиці.</p>' : ""}
    ${current.schedule_applicable === false ? '<p class="alert alert--warn">За поточними даними постачальника графік для цієї адреси може не застосовуватися. Перевірте повідомлення про відключення нижче.</p>' : ""}
    ${snapshot ? `<section class="address-status${tone}">
      <span class="address-status__icon">${reported ? ICONS.outage : outage.reported === false ? ICONS.info : ICONS.unknown}</span>
      <p class="address-status__title">${esc(heading)}</p>
      ${reason || start || end ? `<dl class="address-status__facts">
        ${reason ? `<div><dt>Причина</dt><dd>${esc(reason)}</dd></div>` : ""}
        ${start ? `<div><dt>Час початку</dt><dd>${esc(start)}</dd></div>` : ""}
        ${end ? `<div><dt>Орієнтовне відновлення</dt><dd>${esc(end)}</dd></div>` : ""}
      </dl>` : ""}
      ${facts && outage.sub_type && outage.sub_type !== reason ? `<p class="address-status__note">${esc(outage.sub_type)}</p>` : ""}
      <p class="address-status__meta">${current.source_update || outage.source_update ? `Оновлення інформації постачальника: ${esc(current.source_update || outage.source_update)} · ` : ""}Збережено: ${esc(fmtTime(snapshot.observed_at || snapshot.fetched_at))}</p>
    </section>` : '<p class="notice">Перші дані про адресу ще не збережено. Натисніть «Перевірити зараз».</p>'}
    ${(current.lines || []).map(renderAddressLine).join("")}
    <div class="subscription-detail__section"><h4>Історія адреси</h4>${events.length ? `<span class="muted small">останні ${events.length} ${plural(events.length, ["подія", "події", "подій"])}</span>` : ""}</div>
    ${events.length ? renderAddressHistory(events) : '<p class="muted">Змін ще не зафіксовано.</p>'}
    ${snapshot ? `<details data-key="raw"><summary>Сира відповідь постачальника</summary><pre class="code">${esc(JSON.stringify(snapshot.raw, null, 2))}</pre></details>` : ""}
    ${events.length ? `<details data-key="events"><summary>Дані історії змін (JSON)</summary><pre class="code">${esc(JSON.stringify(events, null, 2))}</pre></details>` : ""}
  </div>`;
}

async function addSubscription(event) {
  event.preventDefault();
  const controller = state.controller;
  const button = $("#addressAdd");
  if (button.disabled) return;
  const body = {
    settlement: state.settlementRequired ? $("#addressSettlement").value : "",
    street: $("#addressStreet").value.trim(),
    building: $("#addressBuilding").value,
    label: $("#addressLabel").value.trim(),
  };
  if ((!body.street && !(state.addressStreetOptional && body.settlement)) || !body.building || (state.settlementRequired && !body.settlement)) {
    setAddressHint(state.settlementRequired ? "Оберіть населений пункт, вулицю та будинок." : "Оберіть вулицю та будинок.", true);
    return;
  }
  button.disabled = true;
  button.textContent = "Додавання…";
  state.addressBusy = true;
  try {
    const result = await getJSON("/api/v1/subscriptions", null, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    });
    if (controller !== state.controller) return;
    toast("Адресу додано до відстеження");
    $("#addressLabel").value = "";
    setAddressHint("");
    await loadSubscriptions(result.subscription?.id ?? result.id ?? null);
  } catch (err) {
    if (err.name === "AbortError" || controller !== state.controller) return;
    setAddressHint(`Не вдалося додати підписку: ${err.message}`, true);
  } finally {
    if (controller === state.controller) {
      state.addressBusy = false;
      button.disabled = false;
      button.textContent = "Додати підписку";
    }
  }
}

async function subscriptionAction(event) {
  const button = event.target.closest("[data-address-action]");
  if (!button || button.disabled || state.addressBusy) return;
  const id = Number(button.dataset.id);
  const subscription = state.subscriptions.find((item) => item.id === id);
  if (!subscription) return;
  const action = button.dataset.addressAction;
  if (action === "archive" && !confirm(`Архівувати «${subscription.label || subscriptionAddress(subscription)}»?\n\nАвтоматичні перевірки зупиняться, історія збережеться. Щоб повернути адресу, додайте її знову.`)) return;
  const controller = state.controller;
  const label = button.textContent;
  const detailRequest = state.subscriptionDetailRequest;
  let queued = false;
  button.disabled = true;
  button.textContent = action === "poll" ? "Перевіряємо…" : "Збереження…";
  state.addressBusy = true;
  try {
    const path = `/api/v1/subscriptions/${encodeURIComponent(id)}`;
    let result;
    if (action === "poll") result = await getJSON(`${path}/poll`, { background: true }, { method: "POST" });
    else if (action === "toggle") await getJSON(path, null, {
      method: "PATCH", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ enabled: !subscription.enabled }),
    });
    else if (action === "archive") await getJSON(path, null, { method: "DELETE" });
    if (controller !== state.controller) return;
    queued = action === "poll" && (result?.queued === true || result?.poll_status === "queued" || result?.poll_status === "running");
    if (queued) {
      button.textContent = result.poll_status === "running" ? "Перевіряємо…" : "Перевірка в черзі…";
      // Навіть якщо перше читання кешу не вдасться, наступне зніме стан
      // очікування після завершення перевірки без змін у даних.
      if (state.subscriptionId === id) state.detailSignature = null;
      toast("Перевірку адреси запущено. Результат з’явиться автоматично.");
      state.addressBusy = false;
      // Це лише читання кешу. Сам запит до постачальника виконується у фоні;
      // далі результат підхопить звичайне оновлення сторінки раз на 30 с.
      await refreshAddressDetail({ force: true });
      return;
    }
    toast(action === "archive" ? "Підписку архівовано. Історію збережено."
      : action === "poll" ? "Дані адреси перевірено" : subscription.enabled ? "Відстеження призупинено" : "Відстеження відновлено");
    state.addressBusy = false;
    await loadSubscriptions();
  } catch (err) {
    if (err.name === "AbortError" || controller !== state.controller) return;
    toast(`Не вдалося виконати дію: ${err.message}`, true);
  } finally {
    if (controller === state.controller) state.addressBusy = false;
    if (controller === state.controller && detailRequest === state.subscriptionDetailRequest && !queued) {
      button.disabled = false;
      button.textContent = label;
    }
  }
}

function initAddressControls() {
  $("#addressesReload").addEventListener("click", loadAddresses);
  $("#addressForm").addEventListener("submit", addSubscription);
  $("#addressSettlement").addEventListener("change", () => {
    $("#addressStreet").value = "";
    state.addressStreetOptional = false;
    $("#addressStreet").required = true;
    $("#addressStreet").placeholder = "Почніть вводити назву вулиці…";
    $("#addressStreet").disabled = state.settlementRequired && !$("#addressSettlement").value;
    state.addressStreets = [];
    $("#addressStreetOptions").innerHTML = "";
    clearAddressBuildings();
    loadAddressStreets();
    if ($("#addressSettlement").value && !$("#addressStreet").disabled) $("#addressStreet").focus();
  });
  const lookupStreet = debounce(loadAddressStreets, 300);
  $("#addressStreet").addEventListener("input", () => {
    state.addressStreetRequest += 1;
    clearAddressBuildings();
    $("#addressStreet")._combo?.setLoading(true);
    lookupStreet();
  });
  // Будинки запитуємо лише для вулиці з довідника, а не для частини назви.
  $("#addressStreet").addEventListener("change", () => {
    const street = $("#addressStreet").value.trim();
    if (state.addressStreets.includes(street)) loadAddressBuildings();
  });
  $("#addressBuilding").addEventListener("change", () => {
    if ($("#addressBuilding").value) $("#addressLabel").focus();
  });
  $("#subscriptionList").addEventListener("click", (event) => {
    const button = event.target.closest("[data-subscription]");
    if (button) selectSubscription(Number(button.dataset.subscription));
  });
  $("#subscriptionDetail").addEventListener("click", subscriptionAction);
}

/* ---------- джерела та стан ---------- */

async function loadSources() {
  const data = await getJSON("/api/v1/sources");
  state.sources = data.sources;
  const select = $("#sourceSelect");
  select.innerHTML = data.sources.map((source) =>
    `<option value="${esc(source.id)}">${esc(source.name)} · ${esc(source.provider)}${source.enabled ? "" : " · опитування вимкнено"}</option>`
  ).join("");
  const requested = new URLSearchParams(location.search).get("source") || storedValue("power_source");
  state.source = data.sources.some((source) => source.id === requested) ? requested : data.default_source;
  select.value = state.source;
  select.disabled = false;
  syncLogsSourceCheckboxes(data.sources);
  updateSourceControls();
}

function syncLogsSourceCheckboxes(sources) {
  const box = $("#logsScope");
  if (!box || !Array.isArray(sources) || !sources.length) return;
  const checked = new Set(
    typeof box.querySelectorAll === "function"
      ? [...box.querySelectorAll('input[type="checkbox"]:checked')].map((el) => el.value)
      : []
  );
  const items = [
    ...sources.map((src) => ({ id: src.id, label: `${src.name} (${src.provider})` })),
    { id: "proxy", label: "Проксі / пул" },
  ];
  box.innerHTML = items.map((item) =>
    `<label class="multi-combo__option"><input type="checkbox" value="${esc(item.id)}"${checked.has(item.id) ? " checked" : ""}><span>${esc(item.label)}</span></label>`
  ).join("");
  updateMultiComboSummary("#logsScope", "#logsScopeSummary");
}

function updateSourceControls() {
  const source = state.sources.find((item) => item.id === state.source);
  const url = safeHttpURL(source?.url);
  $("#refresh").disabled = !source?.enabled;
  $("#refresh").textContent = "Оновити зараз";
  if (url) $("#sourceLink").href = url;
  $("#sourceLink").hidden = !url;
  $("#clientLink").href = clientPageURL();
  $("#publicLink").href = publicPageURL();
  // Адреса сторінки відображає вибране джерело: перезавантаження не повертає старе.
  try {
    const page = new URL(location.href);
    if (page.searchParams.get("source") !== state.source) {
      page.searchParams.set("source", state.source);
      history.replaceState(null, "", page);
    }
  } catch { /* file:// або старий браузер */ }
}

async function changeSource() {
  const source = $("#sourceSelect").value;
  if (source === state.source) return;
  state.controller.abort();
  state.controller = new AbortController();
  state.source = source;
  state.status = null;
  state.snapshot = null;
  state.groups = [];
  state.groupNames = new Map();
  state.todayCache = null;
  state.weekCache.clear();
  state.streetsOffset = 0;
  state.streetsQuery = null;
  state.streetsLoading = false;
  state.streetsRequest += 1;
  state.rawSnapshots = [];
  state.rawSnapshot = null;
  resetAddresses();
  resetSweep();
  $("#streetSearch").value = "";
  $("#chGroup").value = "";
  for (const selector of ["#todayGroup", "#weekGroup", "#weekDay", "#rawSnap", "#chGroupOptions"]) $(selector).innerHTML = "";
  for (const selector of ["#todayCards", "#todaySummary", "#weekTable", "#chTable", "#streetsTable", "#weekLegend", "#todayLegend", "#queueState"]) {
    $(selector).innerHTML = "";
  }
  $("#queueState").hidden = true;
  $("#rawOut .code").textContent = "немає даних";
  $("#streetsCount").textContent = "";
  $("#streetsMore").hidden = true;
  $("#todayEmpty").hidden = false;
  $("#todayEmpty").textContent = "Завантаження…";
  $("#chEmpty").hidden = true;
  $("#liveDot").className = "brand__dot is-load";
  $("#brandSub").textContent = "Завантаження джерела…";
  $("#tick").textContent = "";
  storeValue("power_source", source);
  updateSourceControls();
  await Promise.all([tick(), reloadAll()]);
}

/* Годинник пристрою може розходитися з сервером: тоді відлік і «… тому»
   рахуються за часом сервісу. Розбіжність до 2 с не виправляємо. */
function syncClock(serverTime) {
  const skew = Date.parse(serverTime) - Date.now();
  clock.now = Number.isFinite(skew) && Math.abs(skew) >= 2000 ? () => new Date(Date.now() + skew) : () => new Date();
}

/* Рядок стану перемальовується щосекунди разом із відліком: інакше
   «перевірено … тому» застигає до наступного запиту /status (раз на 30 с). */
function paintStatus() {
  const s = state.status;
  if (!s) return;
  const latest = s.latest_snapshot;
  const checked = s.polling.last_ok_at || s.recent_runs.find((run) => run.ok)?.finished_at;
  let text = !latest ? "даних поки немає"
    : checked ? `перевірено ${fmtAgo(checked)}` : `оновлено ${fmtAgo(latest.fetched_at)}`;
  if (latest?.source_update) text += ` · графік від ${fmtSourceUpdate(latest.source_update)}`;
  if (s.polling.last_error) text += " · помилка опитування";
  $("#brandSub").textContent = text;
}

async function loadStatus() {
  const dot = $("#liveDot");
  try {
    const s = await getJSON("/status");
    state.status = s;
    syncClock(s.server_time);
    const latest = s.latest_snapshot;
    dot.className = "brand__dot " + (!s.polling.enabled ? "" : s.polling.last_error ? "is-err" : "is-ok");
    paintStatus();
    $("#brandSub").title = [
      s.polling.enabled ? `Сервіс перевіряє сайт постачальника кожні ${fmtCountdown(Math.round(s.polling.interval_seconds))}.` : "Опитування вимкнено.",
      latest?.source_update ? `«Графік від» — коли постачальник востаннє змінив графік (${latest.source_update}).` : "",
      latest ? `Знімок #${latest.id}, збережено ${fmtTime(latest.fetched_at)}.` : "Знімків ще немає.",
      `Спосіб: ${FETCHER_LABEL[s.polling.fetcher] || s.polling.fetcher || "—"}; помилок серед останніх опитувань: ${s.recent_runs.filter((r) => !r.ok).length}.`,
      s.polling.last_error ? `Остання помилка: ${s.polling.last_error}` : "",
    ].filter(Boolean).join("\n");
    return s;
  } catch (err) {
    if (err.name === "AbortError") throw err;
    dot.className = "brand__dot is-err";
    $("#brandSub").textContent = `сервіс недоступний: ${err.message}`;
    throw err;
  }
}

function fmtCountdown(secs) {
  return secs < 120 ? `${secs} с` : fmtDuration(Math.ceil(secs / 60));
}

/* Відлік до наступного опитування за часом, який повідомляє сервіс. */
function paintTick() {
  paintStatus();
  const polling = state.status?.polling;
  if (!polling) return;
  if (!polling.enabled) {
    $("#tick").textContent = "опитування вимкнено";
    return;
  }
  if (polling.running === false) {
    $("#tick").textContent = "опитування зупинено";
    return;
  }
  let secs = null;
  if (polling.next_poll_at) secs = Math.round((new Date(polling.next_poll_at) - clock.now()) / 1000);
  else if (polling.interval_seconds > 0) {
    // Старіший сервіс без next_poll_at: цикл вирівнюється за інтервалом.
    const interval = polling.interval_seconds;
    secs = Math.round(interval - ((clock.now() / 1000) % interval));
  }
  $("#tick").textContent = secs != null && secs > 0 ? `наступне опитування через ${fmtCountdown(secs)}` : "опитування…";
  // Опитування почалося — перевіряємо результат за кілька секунд, а не через 30.
  if ((secs == null || secs <= 0) && !paintTick.pending) {
    paintTick.pending = setTimeout(() => { paintTick.pending = null; tick(); }, 5000);
  }
}

async function tick() {
  const controller = state.controller;
  try {
    const s = await loadStatus();
    if (controller !== state.controller) return;
    paintTick();
    clearInterval(tick._t);
    tick._t = setInterval(paintTick, 1000);
    // Новий знімок постачальника — оновлюємо дані без перезавантаження сторінки.
    if (state.snapshot && s.latest_snapshot && s.latest_snapshot.id !== state.snapshot.id && !state.refreshing) {
      state.refreshing = true;
      reloadAll({ auto: true }).then(() => {
        if (controller === state.controller) toast(`Нові дані постачальника · знімок #${s.latest_snapshot.id}`);
      }).finally(() => { state.refreshing = false; });
    }
  } catch (err) {
    if (err.name === "AbortError") return;
    clearInterval(tick._t);
    $("#tick").textContent = "";
  }
  if (activeTab() === "addresses" && controller === state.controller) refreshAddressDetail();
  if (activeTab() === "logs" && controller === state.controller) loadProviderLogs({ silent: true });
  if (activeTab() === "proxy" && controller === state.controller) loadProxy({ silent: true });
  if (activeTab() === "sweep" && controller === state.controller) loadSweep({ silent: true });
}

/* ---------- сьогодні / завтра ---------- */

function preferredGroup() {
  return storedValue(`power_group:${state.source}`) || "";
}

async function loadGroups() {
  const data = await getJSON("/api/v1/groups");
  state.groups = [...data.groups].sort((a, b) => compareGroupCodes(a.code, b.code));
  state.groupNames = new Map(state.groups.map((group) => [group.code, group.name]));
  const options = state.groups.map((g) => `<option value="${esc(g.code)}">${esc(g.name)} · ${esc(g.code)}</option>`).join("");
  // Вибір користувача зберігається між оновленнями даних.
  const weekGroup = $("#weekGroup").value || preferredGroup();
  $("#weekGroup").innerHTML = options;
  if (state.groups.some((group) => group.code === weekGroup)) $("#weekGroup").value = weekGroup;
  const weekDay = $("#weekDay").value;
  $("#weekDay").innerHTML = '<option value="">усі дні</option>'
    + [1, 2, 3, 4, 5, 6, 7].map((d) => `<option value="${d}">${DAY_NAMES[d]}</option>`).join("");
  $("#weekDay").value = /^[1-7]$/.test(weekDay) ? weekDay : "";
  $("#chGroupOptions").innerHTML = state.groups.map((g) => `<option value="${esc(g.code)}" label="${esc(`${g.name} · ${g.code}`)}"></option>`).join("");
}

/* Фактичний графік невеликий (десятки черг × 24 години), тому завантажуємо
   його один раз без фільтра та фільтруємо на клієнті. */
async function loadToday() {
  const box = $("#todayCards");
  $("#todayEmpty").hidden = false;
  $("#todayEmpty").textContent = "Завантаження…";

  try {
    if (!state.todayCache) {
      state.todayCache = await getJSON("/api/v1/today");
      syncTodayGroups(state.todayCache);
    }
    const data = state.todayCache;
    const group = $("#todayGroup").value;
    const allDays = Object.values(data.days);
    const days = allDays
      .map((day) => group
        ? { ...day, groups: day.groups[group] ? { [group]: day.groups[group] } : {} }
        : day)
      .filter((day) => Object.keys(day.groups).length);

    renderTodaySummary(group, days);
    $("#todayEmpty").hidden = days.length > 0;
    renderLegend(days.length ? data.time_type || {} : {}, "#todayLegend");
    if (!days.length) {
      $("#todayEmpty").textContent = group
        ? `Для черги «${groupName(group)}» фактичний графік не опубліковано.`
        : "Фактичний графік поки не опубліковано.";
    }
    box.innerHTML = days.map(renderDayCard).join("") + (days.length ? tomorrowNoteHTML(allDays, state.snapshot?.messages) : "");
    revealNow(box);
  } catch (err) {
    if (err.name === "AbortError") return;
    $("#todayEmpty").textContent = `Помилка: ${err.message}`;
  }
}

/* У фактичному графіку зазвичай лише частина черг, тому фільтр будуємо
   за тим, що справді опубліковано; вибрана черга зберігається. */
function syncTodayGroups(data) {
  const entries = todayGroupEntries(data, state.groups);
  const select = $("#todayGroup");
  const wanted = select.value || preferredGroup();
  select.innerHTML = `<option value="">усі черги (${entries.length})</option>`
    + entries.map(([code, name]) => `<option value="${esc(code)}">${esc(name)} · ${esc(code)}</option>`).join("");
  select.value = entries.some(([code]) => code === wanted) ? wanted : "";
}

function renderTodaySummary(group, days) {
  const box = $("#todaySummary");
  const lead = $("#todayLead");
  if (!group) {
    box.innerHTML = "";
    if (lead) lead.textContent = "Оберіть свою чергу, щоб бачити найближчі відключення.";
    return;
  }
  if (lead) lead.textContent = `${groupName(group)}: найближчі відключення за графіком постачальника.`;
  const now = kyivNow();
  const outlook = scheduleOutlook(days.map((day) => ({ date: day.date, hours: day.groups[group]?.hours })),
    state.todayCache?.time_zone || {}, state.todayCache?.slot_minutes || 60, now);
  // Опубліковано лише минулі дні — прямо кажемо, що на сьогодні графіка ще немає.
  box.innerHTML = outlook.hasData || !days.length ? renderOutlook(outlook, now)
    : '<div class="outlook outlook--unknown"><p class="outlook__now"><span class="outlook__dot" aria-hidden="true"></span>Графік на сьогодні ще не опубліковано</p></div>';
}

/* Черги, які постачальник зараз застосовує (Миколаїв). Неактивні — під спойлером. */
function renderQueueState() {
  const box = $("#queueState");
  const html = queueStateHTML(state.snapshot?.flags, state.snapshot?.fetched_at);
  box.innerHTML = html;
  box.hidden = !html;
}

/* Картка дня з поточного фактичного графіка (сама розмітка — у common.js). */
function renderDayCard(day) {
  return dayCardHTML(day, state.todayCache?.time_zone || {}, state.todayCache?.slot_minutes || 60, kyivNow());
}

/* ---------- тижневий графік ---------- */

async function loadWeek() {
  const group = $("#weekGroup").value;
  const day = $("#weekDay").value;
  const key = `${group}|${day}`;
  const table = $("#weekTable");
  if (!group) {
    $("#weekLegend").innerHTML = "";
    table.innerHTML = '<p class="muted">Черги ще не завантажено.</p>';
    return;
  }

  if (!state.weekCache.has(key)) {
    table.innerHTML = '<p class="muted">Завантаження…</p>';
  }
  try {
    let data = state.weekCache.get(key);
    if (!data) {
      data = await getJSON("/api/v1/schedule", { group, day });
      state.weekCache.set(key, data);
    }

    if (data.schedule_kind === "dated") {
      $("#weekLegend").innerHTML = "";
      table.innerHTML = '<p class="notice">Постачальник публікує графіки за датами, без тижневого шаблону. Перегляньте вкладку «Сьогодні / завтра».</p>';
      return;
    }
    const entry = data.groups[group];
    if (!entry) throw new Error("чергу не знайдено");

    renderLegend(data.time_type || {});
    const grid = renderScheduleGrid(weekRows(entry, kyivNow()), data.time_zone || {}, data.slot_minutes || 60, "День");
    table.innerHTML = grid ? `<h3 class="week-title">${esc(entry.name)}</h3>${grid}` : '<p class="muted">На цей день графіка немає.</p>';
    revealNow(table);
  } catch (err) {
    if (err.name === "AbortError") return;
    table.innerHTML = `<p class="muted">Помилка: ${esc(err.message)}</p>`;
  }
}

function renderLegend(timeType, selector = "#weekLegend") {
  $(selector).innerHTML = renderLegendItems(timeType);
}

/* ---------- вулиці ---------- */

async function loadStreets(append = false) {
  const q = $("#streetSearch").value.trim();
  const table = $("#streetsTable");
  const more = $("#streetsMore");
  // Знімок регіонального постачальника не містить вулиць: довідник (якщо постачальник
  // його надає) збирає адресний сервіс окремо, тож порожній перелік — ще не відмова.
  const noCatalog = `<tbody><tr><td class="muted">Пошук адреси та своєї черги доступний на сайті постачальника за посиланням у шапці.</td></tr></tbody>`;
  const withoutStreets = state.snapshot?.preset.streets_available === false;
  if (withoutStreets && state.addressSupported === false) {
    more.hidden = true;
    $("#streetsCount").textContent = "";
    table.innerHTML = noCatalog;
    return;
  }
  const query = q;
  if (append && (state.streetsLoading || state.streetsQuery !== query || more.hidden)) return;

  const request = ++state.streetsRequest;
  const limit = 200;
  const offset = append ? state.streetsOffset : 0;
  state.streetsLoading = true;
  more.disabled = true;

  if (!append) {
    state.streetsOffset = 0;
    state.streetsQuery = null;
    more.hidden = true;
    table.innerHTML = `<tbody><tr><td class="muted">Завантаження…</td></tr></tbody>`;
    $("#streetsCount").textContent = "";
  }

  try {
    const data = await getJSON("/api/v1/streets", { q, limit, offset });
    // Пошук міг змінитися, поки попередній запит ще виконувався.
    if (request !== state.streetsRequest) return;
    if (withoutStreets && !append && !q && !data.streets.length) {
      $("#streetsCount").textContent = "";
      table.innerHTML = noCatalog;
      return;
    }

    state.streetsOffset = offset + data.streets.length;
    state.streetsQuery = query;
    const total = Number.isInteger(data.total) ? data.total : null;
    $("#streetsCount").textContent = total != null
      ? `Знайдено: ${total} · показано ${state.streetsOffset}`
      : `Показано: ${state.streetsOffset}${data.streets.length < limit ? "" : "+"}`;

    const rows = data.streets.map((s) => `<tr>
      <td class="wrap">${esc(s.name)}</td>
      <td class="nowrap"><span class="badge badge--ok">є в довіднику</span></td>
      <td class="nowrap">${esc(fmtShortTime(s.first_seen_at))}</td>
      <td class="nowrap">${esc(fmtShortTime(s.last_seen_at))}</td>
    </tr>`).join("");

    const body = rows || `<tr><td colspan="4" class="muted">нічого не знайдено</td></tr>`;
    if (append) {
      $("#streetsTable tbody").insertAdjacentHTML("beforeend", body);
    } else {
      table.innerHTML = `<thead><tr><th>Вулиця</th><th>Статус</th><th>Перша поява</th><th>Остання поява</th></tr></thead><tbody>${body}</tbody>`;
    }
    more.hidden = total != null ? state.streetsOffset >= total : data.streets.length < limit;
  } catch (err) {
    if (err.name === "AbortError" || request !== state.streetsRequest) return;
    toast(`Вулиці: ${err.message}`, true);
    if (!append) {
      table.innerHTML = `<tbody><tr><td colspan="4" class="muted">Помилка: ${esc(err.message)}</td></tr></tbody>`;
    }
  } finally {
    if (request === state.streetsRequest) {
      state.streetsLoading = false;
      more.disabled = false;
    }
  }
}

/* ---------- історія ---------- */

async function loadChanges() {
  const params = {
    section: $("#chSection").value,
    entity: $("#chGroup").value.trim(),
    hours: $("#chHours").value,
    limit: 500,
  };
  const table = $("#chTable");
  table.innerHTML = `<tbody><tr><td class="muted">Завантаження…</td></tr></tbody>`;

  try {
    const data = await getJSON("/api/v1/changes", params);
    $("#chEmpty").hidden = data.count > 0;
    $("#chEmpty").textContent = data.count ? "" : "За вибраний період змін не знайдено.";
    table.innerHTML = data.count
      ? `<thead><tr>
          <th>Коли</th><th>Розділ</th><th>Зміна</th><th>Об’єкт</th><th>Було</th><th>Стало</th><th>Знімок</th>
        </tr></thead><tbody>${data.changes.map((c) => `<tr>
          <td class="nowrap">${esc(fmtShortTime(c.detected_at))}</td>
          <td class="nowrap">${esc(SECTION_LABEL[c.section] || c.section)}</td>
          <td>${esc(CHANGE_LABEL[c.change_type] || c.change_type)}</td>
          <td class="wrap" title="${esc(c.entity || "")}">${esc(changeEntityLabel(c))}</td>
          <td>${changeValue(c.old_value)}</td>
          <td>${changeValue(c.new_value)}</td>
          <td class="mono">#${esc(c.snapshot_id)}</td>
        </tr>`).join("")}</tbody>`
      : "";
  } catch (err) {
    if (err.name === "AbortError") return;
    $("#chEmpty").hidden = false;
    $("#chEmpty").textContent = `Помилка: ${err.message}`;
    table.innerHTML = `<tbody><tr><td class="muted">не вдалося завантажити історію</td></tr></tbody>`;
  }
}

/* ---------- сирий знімок ---------- */

async function loadRaw() {
  try {
    const sel = $("#rawSnap");
    if (!sel.options.length) {
      const data = await getJSON("/api/v1/snapshots", { hours: 168, limit: 100 });
      state.rawSnapshots = data.snapshots;
      if (state.snapshot && !data.snapshots.some((snap) => snap.id === state.snapshot.id)) {
        state.rawSnapshots.unshift(state.snapshot);
      }
      sel.innerHTML = state.rawSnapshots.map((s) =>
        `<option value="${esc(s.id)}">#${esc(s.id)} · ${esc(fmtTime(s.fetched_at))}${s.changed ? " · змінено" : ""}</option>`).join("")
        || `<option value="">знімків немає</option>`;
      sel.value = state.snapshot?.id || state.rawSnapshots[0]?.id || "";
    }
    state.rawSnapshot = sel.value
      ? await getJSON("/api/v1/snapshot", { id: sel.value }) : null;
    renderRaw();
  } catch (err) {
    if (err.name === "AbortError") return;
    $("#rawOut .code").textContent = `Помилка: ${err.message}`;
  }
}

function renderRaw() {
  const out = $("#rawOut .code");
  const snap = state.rawSnapshot || state.snapshot;
  if (!snap) { out.textContent = "немає даних"; return; }

  const presetData = snap.preset.data || {};
  const firstGroup = Object.keys(presetData)[0];
  const pick = {
    summary: {
      source_id: snap.source_id,
      id: snap.id,
      fetched_at: snap.fetched_at,
      source_update: snap.source_update,
      today_ts: snap.today_ts,
      today_date: snap.today_date,
      week_day_index: snap.week_day_index,
      content_hash: snap.content_hash,
      flags: snap.flags,
      streets_count: snap.streets.length,
      preset_groups: Object.keys(presetData).length,
      preset_days: firstGroup ? Object.keys(presetData[firstGroup] || {}).length : 0,
      fact_dates: Object.keys(snap.fact.data || {}),
      sch_names: snap.preset.sch_names,
      time_type: snap.preset.time_type,
    },
    streets: snap.streets,
    preset: snap.preset,
    fact: snap.fact,
    messages: snap.messages,
  };
  out.textContent = JSON.stringify(pick[state.rawTab], null, 2);
}

/* ---------- проксі ---------- */

function renderProxyHealth(proxy, check) {
  const box = $("#proxyHealthBox");
  if (!box) return;
  const info = proxy ? `<p class="muted small">Активний URL: <code>${esc(proxy.url || proxy.socks5h_url || `socks5h://${proxy.host}:${proxy.port}`)}</code></p>
    <p class="proxy-health__protocols muted small">
      <span>SOCKS5h: <code>${esc(proxy.socks5h_url || `socks5h://${proxy.host}:${proxy.port}`)}</code></span>
      <span>SOCKS4: <code>${esc(proxy.socks4_url || `socks4://${proxy.host}:${proxy.port}`)}</code></span>
      <span>HTTP: <code>${esc(proxy.http_url || `http://${proxy.host}:${proxy.port}`)}</code></span>
    </p>
    <p class="muted small">Таймаути: підключення ${esc(proxy.connect_timeout ?? 15)} с, читання ${esc(proxy.read_timeout ?? 60)} с, запис ${esc(proxy.write_timeout ?? 60)} с.</p>
    ${proxy.has_auth ? '<p class="muted small">Авторизацію проксі налаштовано.</p>' : ""}` : "";
  if (!check) {
    box.innerHTML = `${info}<p class="muted">Натисніть «Перевірити зв’язок», щоб визначити поточний зовнішній IP та час відгуку через <code>https://api.ipify.org</code>.</p>`;
    return;
  }
  if (check.ok) {
    box.innerHTML = `${info}<div class="alert alert--info" role="status">
      <strong>Зв’язок через проксі працює (${esc(check.protocol || check.proxy_type)})</strong> · зовнішній IP: <code>${esc(check.external_ip || check.ip)}</code> · час відгуку: <strong>${esc(check.latency_ms)} мс</strong>${check.checked_at ? ` · перевірено ${esc(fmtTime(check.checked_at))}` : ""}
    </div>`;
  } else {
    box.innerHTML = `${info}<div class="alert alert--danger" role="status">
      <strong>Проксі недоступний (${esc(check.error_code || "помилка")})</strong>: ${esc(check.error || "не вдалося виконати запит")} · час очікування: ${esc(check.latency_ms)} мс
    </div>`;
  }
}

function renderProxyPool(pool) {
  const summaryBox = $("#proxyPoolSummary");
  const empty = $("#proxyPoolEmpty");
  const table = $("#proxyPoolTable");
  if (!summaryBox || !empty || !table) return;
  if (!pool) {
    summaryBox.innerHTML = "";
    empty.hidden = false;
    table.innerHTML = "";
    return;
  }
  const items = pool.proxies || [];
  summaryBox.innerHTML = [
    `<span class="badge ${pool.alive_count ? "badge--ok" : ""}">Активних у пулі: ${esc(pool.alive_count ?? 0)} / ${esc(pool.total_count ?? items.length)}</span>`,
    pool.top_score ? `<span class="badge badge--accent">Найкращий рейтинг: ${esc(pool.top_score)} / 100</span>` : "",
    pool.scanning ? `<span class="badge badge--accent">Пошук і перевірка тривають…</span>` : "",
    pool.last_scan_at ? `<span class="badge">Останнє оновлення: ${esc(fmtTime(pool.last_scan_at))} (${esc(fmtAgo(pool.last_scan_at))})</span>` : "",
    pool.last_scan_error ? `<span class="badge badge--danger">Помилка сканера: ${esc(pool.last_scan_error)}</span>` : "",
  ].filter(Boolean).join(" ");

  empty.hidden = items.length > 0;
  empty.textContent = items.length ? "" : "Пул проксі порожній. Імпортуйте список, додайте адресу вручну або натисніть «Оновити пул зараз».";
  if (!items.length) {
    table.innerHTML = "";
    return;
  }
  table.innerHTML = `<thead><tr>
      <th>#</th><th>Адреса проксі</th><th>Рейтинг</th><th>Статус та IP</th><th>Час відгуку</th><th>Статистика (перевірки / ДТЕК)</th><th>Дії</th>
    </tr></thead><tbody>${items.map((item) => {
      const score = Number(item.score || 0);
      const scoreCls = score >= 70 ? "badge--ok" : score >= 40 ? "badge--accent" : "badge--danger";
      const pending = !item.alive && !item.last_checked_at && !item.last_error
        && !Number(item.ok_count || 0) && !Number(item.fail_count || 0);
      const aliveCls = item.alive ? "badge--ok" : pending ? "" : "badge--danger";
      const aliveLabel = item.alive ? "Активний" : pending ? "Очікує перевірки" : "Недоступний";
      const latency = item.latency_ms != null ? `${Math.round(Number(item.latency_ms))} мс` : "—";
      const ipText = item.external_ip ? `<div class="mono small muted">IP: ${esc(item.external_ip)} (${esc(item.country || "країну не визначено")})</div>` : "";
      const errText = item.last_error ? `<div class="muted small">${esc(String(item.last_error).slice(0, 90))}</div>` : "";
      return `<tr>
        <td class="nowrap mono">#${esc(item.rank)}</td>
        <td><div class="mono"><strong>${esc(item.url || item.address)}</strong></div><div class="muted small">джерело: ${esc(item.source || "—")}</div><div class="muted small">${item.has_auth ? "З авторизацією" : "Без авторизації"}</div></td>
        <td class="nowrap"><span class="badge ${scoreCls}">${esc(score.toFixed(1))} / 100</span></td>
        <td><div><span class="badge ${aliveCls}">${aliveLabel}</span></div>${ipText}${errText}</td>
        <td class="nowrap mono">${esc(latency)}</td>
        <td class="nowrap small"><div>OK: ${esc(item.ok_count || 0)} · збоїв: ${esc(item.fail_count || 0)}</div><div class="muted">ДТЕК OK: ${esc(item.dtek_ok_count || 0)} · збоїв: ${esc(item.dtek_fail_count || 0)}</div></td>
        <td class="nowrap">
          <button class="btn btn--sm" type="button" data-pool-action="use" data-address="${esc(item.address)}">Зробити основним</button>
          <button class="btn btn--sm" type="button" data-pool-action="check" data-host="${esc(item.host)}" data-port="${esc(item.port)}" data-protocol="${esc(item.protocol || "auto")}">Перевірити</button>
          <button class="btn btn--sm btn--danger" type="button" data-pool-action="remove" data-address="${esc(item.address)}">×</button>
        </td>
      </tr>`;
    }).join("")}</tbody>`;
}

function applyProxyManagedState(required) {
  state.proxyRequired = !!required;
  const notice = $("#proxyManagedNotice");
  if (notice) notice.hidden = !state.proxyRequired;
  for (const sel of ["#proxyEnabled", "#proxyHost", "#proxyPort", "#proxyType", "#proxySaveBtn"]) {
    const el = $(sel);
    if (el) el.disabled = state.proxyRequired;
  }
}

function fmtBytesCompact(bytes) {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return "0 Б";
  if (n < 1024) return `${Math.round(n)} Б`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} КіБ`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} МіБ`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(2)} ГіБ`;
}

function renderProxyHubCheck(check) {
  const box = $("#proxyHubHealthBox");
  if (!box) return;
  if (!check) {
    box.innerHTML = "";
    return;
  }
  if (check.ok) {
    const sample = check.sample_proxy;
    const sampleInfo = sample
      ? ` · проксі: <code>${esc(sample.protocol)}://${esc(sample.host)}:${esc(sample.port)}</code>`
        + `${sample.country ? ` (${esc(sample.country)})` : ""}`
        + `${sample.latency_ms != null ? ` · ${esc(Math.round(sample.latency_ms))} мс` : ""}`
      : "";
    const repInfo = check.report_accepted === true
      ? " · /api/v1/report OK"
      : check.report_accepted === false
        ? " · /api/v1/report відхилено"
        : "";
    box.innerHTML = `<div class="alert alert--info"><strong>ProxyHub працює</strong> (${esc(check.elapsed_ms)} мс)${sampleInfo}${repInfo}</div>`;
  } else {
    box.innerHTML = `<div class="alert alert--danger"><strong>ProxyHub недоступний</strong> (${esc(check.elapsed_ms ?? 0)} мс): ${esc(check.error || "немає доступних проксі")}</div>`;
  }
}

function renderProxyHub(data, { populateForm = true } = {}) {
  if (!data) return;
  const cfg = data.config || {};
  const metrics = data.metrics || {};
  const stats = data.stats || null;
  state.proxyHubEnvManaged = !!data.env_managed;

  const managedNotice = $("#proxyHubManagedNotice");
  if (managedNotice) managedNotice.hidden = !state.proxyHubEnvManaged;
  const legacyNotice = $("#proxyLegacyDisabledNotice");
  if (legacyNotice) legacyNotice.hidden = data.legacy_pool_enabled !== false;

  const summary = $("#proxyHubSummary");
  if (summary) {
    const modeLabel = { fallback: "Резерв", primary: "Основний", off: "Вимкнено" }[cfg.mode] || cfg.mode || "—";
    const badges = [
      `<span class="badge ${cfg.active ? "badge--ok" : ""}">${cfg.active ? "Активний" : "Вимкнено"} · ${esc(modeLabel)}</span>`,
      cfg.api_key_set
        ? `<span class="badge badge--accent">API-ключ: ${esc(cfg.api_key_prefix || "phk_")}…</span>`
        : '<span class="badge">Гостьовий режим (без ключа)</span>',
      stats?.total_alive != null
        ? `<span class="badge badge--ok">Живих у ProxyHub: ${esc(fmtCount(stats.total_alive))}</span>`
        : "",
      metrics.fallback_attempts
        ? `<span class="badge">Резервні спроби: ${esc(metrics.fallback_ok || 0)} OK / ${esc(metrics.fallback_fail || 0)} збоїв</span>`
        : "",
      metrics.reports_sent
        ? `<span class="badge">Звітів надіслано: ${esc(metrics.reports_sent)}</span>`
        : "",
      (metrics.bytes_sent || metrics.bytes_received)
        ? `<span class="badge">Трафік: ↑ ${esc(fmtBytesCompact(metrics.bytes_sent))} / ↓ ${esc(fmtBytesCompact(metrics.bytes_received))}</span>`
        : "",
      data.last_error ? `<span class="badge badge--danger">${esc(String(data.last_error).slice(0, 90))}</span>` : "",
    ];
    summary.innerHTML = badges.filter(Boolean).join(" ");
  }

  if (populateForm) {
    const setVal = (sel, val) => { const el = $(sel); if (el) el.value = val; };
    setVal("#proxyHubEnabled", cfg.enabled ? "1" : "0");
    setVal("#proxyHubMode", cfg.mode || "fallback");
    setVal("#proxyHubUrl", cfg.base_url || "https://proxy.example.invalid");
    setVal("#proxyHubApiKey", "");
    setVal("#proxyHubCountries", Array.isArray(cfg.countries) ? cfg.countries.join(",") : "UA,PL,DE,NL,CZ,RO");
    setVal("#proxyHubProtocols", Array.isArray(cfg.protocols) ? cfg.protocols.join(",") : "socks5,http,https");
    setVal("#proxyHubAnonymity", cfg.anonymity || "");
    const allowAny = $("#proxyHubAllowAny");
    if (allowAny) allowAny.checked = cfg.allow_any_country !== false;
  }
  for (const sel of [
    "#proxyHubEnabled", "#proxyHubMode", "#proxyHubUrl", "#proxyHubApiKey",
    "#proxyHubCountries", "#proxyHubProtocols", "#proxyHubAnonymity",
    "#proxyHubAllowAny", "#proxyHubSaveBtn",
  ]) {
    const el = $(sel);
    if (el) el.disabled = state.proxyHubEnvManaged;
  }
  renderProxyHubCheck(data.last_check);
}

async function loadProxyHub({ silent = false } = {}) {
  const card = $("#proxyHubCard");
  if (!card) return;
  try {
    const data = await getJSON("/api/admin/proxy/hub");
    renderProxyHub(data, { populateForm: !silent });
  } catch (err) {
    if (err.name === "AbortError") return;
    const hint = $("#proxyHubFormHint");
    if (!silent && hint) {
      hint.textContent = `ProxyHub недоступний: ${err.message}`;
      hint.className = "address-form__hint is-error";
    }
  }
}

async function saveProxyHub(event) {
  event.preventDefault();
  if (state.proxyHubEnvManaged) return;
  const btn = $("#proxyHubSaveBtn");
  const hint = $("#proxyHubFormHint");
  const urlInput = $("#proxyHubUrl");
  const baseUrl = (urlInput?.value || "").trim();
  if (!baseUrl.startsWith("http://") && !baseUrl.startsWith("https://")) {
    if (urlInput) {
      urlInput.setAttribute("aria-invalid", "true");
      urlInput.focus();
    }
    if (hint) {
      hint.textContent = "Вкажіть коректну адресу API (http:// або https://).";
      hint.className = "address-form__hint is-error";
    }
    return;
  }
  if (urlInput) urlInput.removeAttribute("aria-invalid");
  if (btn) btn.disabled = true;
  if (hint) {
    hint.textContent = "Збереження параметрів ProxyHub…";
    hint.className = "address-form__hint";
  }
  const payload = {
    enabled: $("#proxyHubEnabled")?.value === "1",
    mode: $("#proxyHubMode")?.value || "fallback",
    base_url: baseUrl,
    countries: ($("#proxyHubCountries")?.value || "").trim(),
    protocols: ($("#proxyHubProtocols")?.value || "").trim(),
    anonymity: $("#proxyHubAnonymity")?.value || "",
    allow_any_country: !!$("#proxyHubAllowAny")?.checked,
  };
  const keyVal = ($("#proxyHubApiKey")?.value || "").trim();
  if (keyVal) payload.api_key = keyVal;
  try {
    const data = await getJSON("/api/admin/proxy/hub", null, {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    renderProxyHub(data, { populateForm: true });
    if (hint) {
      hint.textContent = "Налаштування ProxyHub збережено.";
      hint.className = "address-form__hint";
    }
    toast("Налаштування ProxyHub оновлено");
  } catch (err) {
    if (err.name === "AbortError") return;
    if (hint) {
      hint.textContent = `Помилка: ${err.message}`;
      hint.className = "address-form__hint is-error";
    }
  } finally {
    if (btn) btn.disabled = state.proxyHubEnvManaged;
  }
}

async function checkProxyHubHealth() {
  const btn = $("#proxyHubCheckBtn");
  if (!btn || btn.disabled) return;
  const oldLabel = btn.textContent;
  btn.disabled = true;
  btn.textContent = "Перевірка…";
  try {
    const result = await getJSON("/api/admin/proxy/hub/check", null, { method: "POST" });
    renderProxyHubCheck(result);
    if (result.ok) {
      toast(`ProxyHub OK (${result.elapsed_ms} мс)`);
    } else {
      toast(`ProxyHub: ${result.error || "немає доступних проксі"}`, true);
    }
    loadProxyHub({ silent: true });
  } catch (err) {
    if (err.name === "AbortError") return;
    toast(`Помилка перевірки ProxyHub: ${err.message}`, true);
  } finally {
    btn.disabled = false;
    btn.textContent = oldLabel;
  }
}

async function loadProxy({ silent = false } = {}) {
  try {
    const data = await getJSON("/api/admin/proxy");
    applyProxyManagedState(data.provider_proxy_required);
    if (!silent) {
      $("#proxyEnabled").value = data.enabled ? "1" : "0";
      $("#proxyHost").value = data.host || "192.168.0.2";
      $("#proxyPort").value = String(data.port || 1086);
      $("#proxyType").value = data.proxy_type || "socks5h";
      $("#proxyFormHint").textContent = "";
    }
    renderProxyHealth(data, data.last_health_check);
    renderProxyPool(data.pool);
  } catch (err) {
    if (err.name === "AbortError") return;
    if (!silent) {
      $("#proxyFormHint").textContent = `Помилка завантаження: ${err.message}`;
      $("#proxyFormHint").className = "address-form__hint is-error";
    }
  }
  await loadProxyHub({ silent });
}

async function scanProxyPool() {
  const btn = $("#proxyPoolScanBtn");
  if (!btn || btn.disabled) return;
  const oldText = btn.textContent;
  btn.disabled = true;
  btn.textContent = "Пошук і перевірка…";
  try {
    const pool = await getJSON("/api/admin/proxy/pool/scan", null, { method: "POST" });
    renderProxyPool(pool);
    toast(`Пул оновлено: активних ${pool.alive_count || 0} із ${pool.total_count || 0}`);
  } catch (err) {
    if (err.name === "AbortError") return;
    toast(`Не вдалося оновити пул проксі: ${err.message}`, true);
  } finally {
    btn.disabled = false;
    btn.textContent = oldText;
  }
}

async function addProxyPoolCandidate(event) {
  event.preventDefault();
  const btn = $("#proxyPoolAddBtn");
  if (btn?.disabled) return;
  const hint = $("#proxyPoolAddHint");
  const host = ($("#proxyPoolAddHost")?.value || "").trim();
  const port = Number($("#proxyPoolAddPort")?.value);
  const protocol = $("#proxyPoolAddProtocol")?.value || "auto";
  const username = $("#proxyPoolAddUsername")?.value || "";
  const password = $("#proxyPoolAddPassword")?.value || "";
  if (!host || !Number.isInteger(port) || port < 1 || port > 65535) {
    if (hint) {
      hint.textContent = "Вкажіть коректний хост і порт (1..65535).";
      hint.className = "address-form__hint is-error";
    }
    return;
  }
  if (btn) btn.disabled = true;
  if (hint) {
    hint.textContent = "Перевіряємо проксі та додаємо в пул…";
    hint.className = "address-form__hint";
  }
  try {
    const res = await getJSON("/api/admin/proxy/pool", null, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ host, port, protocol, ...(username || password ? { username, password } : {}) }),
    });
    renderProxyPool(res.pool);
    const checked = res.checked || {};
    if (hint) {
      hint.textContent = checked.alive
        ? `Додано: активний (IP ${checked.external_ip || "—"}, ${checked.latency_ms} мс, рейтинг ${checked.score})`
        : `Додано до пулу, але зараз недоступний (${checked.last_error || "немає відповіді"})`;
      hint.className = checked.alive ? "address-form__hint" : "address-form__hint is-error";
    }
    $("#proxyPoolAddHost").value = "";
    $("#proxyPoolAddPort").value = "";
    $("#proxyPoolAddUsername").value = "";
    $("#proxyPoolAddPassword").value = "";
  } catch (err) {
    if (err.name === "AbortError") return;
    if (hint) {
      hint.textContent = `Помилка: ${err.message}`;
      hint.className = "address-form__hint is-error";
    }
  } finally {
    if (btn) btn.disabled = false;
  }
}

async function importProxyPool(event) {
  event.preventDefault();
  const btn = $("#proxyPoolImportBtn");
  const input = $("#proxyPoolImportText");
  const protocol = $("#proxyPoolImportProtocol");
  const hint = $("#proxyPoolImportHint");
  const errors = $("#proxyPoolImportErrors");
  if (!btn || btn.disabled) return;
  errors.innerHTML = "";
  errors.hidden = true;
  const text = input.value;
  if (!text.trim()) {
    hint.textContent = "Вставте список проксі або посилання на список Webshare.";
    hint.className = "address-form__hint is-error";
    return;
  }
  const oldLabel = btn.textContent;
  for (const control of [btn, input, protocol]) control.disabled = true;
  btn.textContent = "Імпортую…";
  hint.textContent = "Зберігаємо проксі в пул…";
  hint.className = "address-form__hint";
  try {
    const result = await getJSON("/api/admin/proxy/pool/import", null, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ text, protocol: protocol.value || "http" }),
    });
    renderProxyPool(result.pool);
    const count = (value) => Number.isSafeInteger(value) && value >= 0 ? value : 0;
    const invalid = count(result.invalid);
    hint.textContent = `Додано: ${count(result.added)}; оновлено: ${count(result.updated)}; повторів: ${count(result.duplicates)}; некоректних: ${invalid}.`
      + (result.checking ? " Перевірка доступності триває у фоні." : "");
    hint.className = invalid ? "address-form__hint is-error" : "address-form__hint";
    const lineErrors = Array.isArray(result.errors) ? result.errors : [];
    errors.innerHTML = lineErrors.map((item) => {
      const line = Number.isSafeInteger(item.line) && item.line > 0 ? item.line : "—";
      return `<li>Рядок ${line}: ${esc(item.error || "Невірний формат проксі.")}</li>`;
    }).join("");
    errors.hidden = lineErrors.length === 0;
    // Keep rejected lines available for correction, and keep every draft after a failed request.
    if (!invalid && !lineErrors.length) input.value = "";
  } catch (err) {
    if (err.name === "AbortError") return;
    hint.textContent = "Не вдалося імпортувати список. Перевірте формат або доступність посилання та спробуйте ще раз.";
    hint.className = "address-form__hint is-error";
  } finally {
    for (const control of [btn, input, protocol]) control.disabled = false;
    btn.textContent = oldLabel;
  }
}

async function proxyPoolAction(event) {
  const btn = event.target.closest("[data-pool-action]");
  if (!btn || btn.disabled) return;
  const action = btn.dataset.poolAction;
  btn.disabled = true;
  try {
    if (action === "use") {
      const data = await getJSON("/api/admin/proxy/pool/use", null, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ address: btn.dataset.address }),
      });
      $("#proxyEnabled").value = data.enabled ? "1" : "0";
      $("#proxyHost").value = data.host;
      $("#proxyPort").value = String(data.port);
      $("#proxyType").value = data.proxy_type;
      renderProxyHealth(data, data.last_health_check);
      renderProxyPool(data.pool);
      toast(`Основний проксі змінено на ${data.host}:${data.port}`);
    } else if (action === "check") {
      const res = await getJSON("/api/admin/proxy/pool", null, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          host: btn.dataset.host,
          port: Number(btn.dataset.port),
          protocol: btn.dataset.protocol || "auto",
        }),
      });
      renderProxyPool(res.pool);
      const c = res.checked || {};
      toast(c.alive ? `Проксі ${c.address} активний (${c.latency_ms} мс, рейтинг ${c.score})` : `Проксі ${c.address} недоступний`, !c.alive);
    } else if (action === "remove") {
      const res = await getJSON("/api/admin/proxy/pool", { address: btn.dataset.address }, { method: "DELETE" });
      renderProxyPool(res.pool);
      toast(`Проксі ${btn.dataset.address} видалено з пулу`);
    }
  } catch (err) {
    if (err.name === "AbortError") return;
    toast(`Помилка: ${err.message}`, true);
  } finally {
    btn.disabled = false;
  }
}

async function saveProxy(event) {
  event.preventDefault();
  if (state.proxyRequired) return;
  const btn = $("#proxySaveBtn");
  const hint = $("#proxyFormHint");
  const host = $("#proxyHost").value.trim();
  const port = Number($("#proxyPort").value);
  if (!host || !Number.isInteger(port) || port < 1 || port > 65535) {
    hint.textContent = "Вкажіть коректний хост та порт (1..65535).";
    hint.className = "address-form__hint is-error";
    return;
  }
  btn.disabled = true;
  hint.textContent = "Збереження…";
  hint.className = "address-form__hint";
  try {
    const data = await getJSON("/api/admin/proxy", null, {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        enabled: $("#proxyEnabled").value === "1",
        host,
        port,
        proxy_type: $("#proxyType").value,
      }),
    });
    hint.textContent = "Налаштування проксі збережено.";
    renderProxyHealth(data, data.last_health_check);
    toast("Налаштування проксі оновлено");
  } catch (err) {
    if (err.name === "AbortError") return;
    hint.textContent = `Помилка: ${err.message}`;
    hint.className = "address-form__hint is-error";
  } finally {
    btn.disabled = false;
  }
}

async function checkProxyHealth() {
  const btn = $("#proxyCheckBtn");
  btn.disabled = true;
  const oldLabel = btn.textContent;
  btn.textContent = "Перевірка…";
  const host = ($("#proxyHost")?.value || "").trim();
  const port = Number($("#proxyPort")?.value);
  const proxyType = $("#proxyType")?.value || "socks5h";
  const options = { method: "POST" };
  if (!state.proxyRequired && host && Number.isInteger(port) && port >= 1 && port <= 65535) {
    options.headers = { "Content-Type": "application/json" };
    options.body = JSON.stringify({ host, port, proxy_type: proxyType });
  }
  try {
    const result = await getJSON("/api/admin/proxy/check", null, options);
    renderProxyHealth(result, result);
    if (result.ok) {
      toast(`Проксі OK: IP ${result.external_ip} (${result.latency_ms} мс)`);
    } else {
      toast(`Проксі недоступний: ${result.error}`, true);
    }
  } catch (err) {
    if (err.name === "AbortError") return;
    toast(`Помилка перевірки проксі: ${err.message}`, true);
  } finally {
    btn.disabled = false;
    btn.textContent = oldLabel;
  }
}

/* ---------- віддалені воркери ---------- */

const WORKER_STATUS_META = {
  online: { label: "ONLINE", cls: "badge--ok" },
  tight: { label: "TIGHT (RAM)", cls: "badge--warn" },
  shedding: { label: "SHEDDING", cls: "badge--danger" },
  paused: { label: "ПАУЗА", cls: "badge--warn" },
  cooldown: { label: "COOLDOWN", cls: "badge--danger" },
  offline: { label: "OFFLINE", cls: "" },
};

function scheduleWorkersRefresh() {
  clearTimeout(state.workersTimer);
  state.workersTimer = null;
  if (activeTab() !== "workers" || document.visibilityState === "hidden") return;
  state.workersTimer = setTimeout(() => {
    if (activeTab() === "workers" && document.visibilityState !== "hidden") {
      loadWorkers({ silent: true });
    }
  }, 5000);
}

function workerMeterHTML(label, valueText, value, max, tone) {
  const safeMax = Math.max(1, Number(max) || 1);
  const safeVal = Math.max(0, Math.min(safeMax, Number(value) || 0));
  const toneCls = tone ? ` worker-meter--${tone}` : "";
  return `<div class="worker-meter-row">
    <div class="worker-meter-row__label"><span>${esc(label)}</span><span>${esc(valueText)}</span></div>
    <progress class="worker-meter${toneCls}" max="${esc(safeMax)}" value="${esc(safeVal)}" aria-label="${esc(label)}"></progress>
  </div>`;
}

function renderWorkerCard(w) {
  const meta = WORKER_STATUS_META[w.status] || { label: String(w.status || "—").toUpperCase(), cls: "" };
  const t = w.telemetry || {};
  const st = w.stats || {};
  const memTotal = Number(t.mem_total_mb || 0);
  const memAvail = Number(t.mem_available_mb || 0);
  const memUsed = Math.max(0, memTotal - memAvail);
  const memTone = t.pressure_state === "shedding" ? "danger" : t.pressure_state === "tight" ? "warn" : "ok";

  const swapUsed = Number(t.swap_used_mb || 0);
  const swapCap = Number(w.limits_override?.max_swap_used_mb || 64);
  const swapDelta = Number(t.swap_growth_30s_mb || 0);
  const swapTone = swapUsed > swapCap ? "danger" : swapUsed > swapCap * 0.6 ? "warn" : "ok";

  const chrRss = Number(t.chromium_rss_mb || 0);
  const chrCap = Number(w.limits_override?.chromium_recycle_rss_mb || 350);
  const chrTone = chrRss > chrCap ? "danger" : chrRss > chrCap * 0.8 ? "warn" : "ok";

  const psi = t.mem_psi_some_avg10 != null ? Number(t.mem_psi_some_avg10) : null;
  const psiTone = psi != null && psi >= 25 ? "danger" : psi != null && psi >= 10 ? "warn" : "ok";

  const homeBadge = t.home_proxy_ok === true
    ? '<span class="badge badge--ok">Домашній проксі: OK</span>'
    : t.home_proxy_ok === false
      ? '<span class="badge badge--danger">Домашній проксі: збій</span>'
      : '<span class="badge">Домашній проксі: —</span>';
  const hubBadge = t.proxyhub_ok === true
    ? '<span class="badge badge--ok">ProxyHub: OK</span>'
    : t.proxyhub_ok === false
      ? '<span class="badge badge--danger">ProxyHub: збій</span>'
      : '<span class="badge">ProxyHub: —</span>';

  const curSlots = w.limits_override?.max_browser_slots ?? t.max_browser_slots ?? 1;
  const curMinMem = w.limits_override?.min_mem_available_mb ?? 180;
  const isPaused = !!w.paused;

  return `<article class="card worker-card" data-worker-id="${esc(w.worker_id)}">
    <div class="worker-card__head">
      <div class="worker-card__title">
        <h3>${esc(w.worker_id)}</h3>
        <span class="badge ${meta.cls}">${esc(meta.label)}</span>
        <span class="badge">${esc(w.arch || "—")} · v${esc(w.version || "—")}</span>
      </div>
      <div class="worker-card__meta">IP: <code>${esc(w.peer_ip || "—")}</code> · ${esc(w.last_seen_ago_secs ?? 0)} с тому</div>
    </div>
    <div class="legend">
      <span class="badge">Слоти Chromium: ${esc(t.in_flight_browser ?? 0)} / ${esc(t.max_browser_slots ?? 1)} (вільно ${esc(t.available_browser_slots ?? 0)})</span>
      ${homeBadge}
      ${hubBadge}
      ${t.cpu_load_1m != null ? `<span class="badge">Load 1m: ${esc(Number(t.cpu_load_1m).toFixed(2))}</span>` : ""}
    </div>
    <div class="worker-card__meters">
      ${workerMeterHTML("RAM зайнято", `${memUsed} / ${memTotal} МіБ (вільно ${memAvail})`, memUsed, Math.max(1, memTotal), memTone)}
      ${workerMeterHTML("Swap", `${swapUsed} / ліміт ${swapCap} МіБ (Δ30с: ${swapDelta >= 0 ? "+" : ""}${swapDelta})`, swapUsed, Math.max(1, swapCap), swapTone)}
      ${workerMeterHTML("Chromium RSS", t.chromium_running ? `${chrRss} / ${chrCap} МіБ` : "спить (0 МіБ)", chrRss, Math.max(1, chrCap), chrTone)}
      ${workerMeterHTML("Memory PSI (avg10)", psi != null ? `${psi.toFixed(1)}%` : "н/д", psi ?? 0, 100, psiTone)}
    </div>
    <dl class="address-status__facts sweep-stats">
      <div><dt>Виконано</dt><dd>${esc(fmtCount(st.jobs_completed || 0))}</dd></div>
      <div><dt>Помилок</dt><dd>${esc(fmtCount(st.jobs_failed || 0))}</dd></div>
      <div><dt>Відхилено (RAM/Swap)</dt><dd>${esc(fmtCount(st.jobs_rejected_pressure || 0))}</dd></div>
      <div><dt>Середній час</dt><dd>${esc(st.avg_latency_ms || 0)} мс</dd></div>
      <div><dt>Трафік</dt><dd>↑ ${esc(fmtBytesCompact(st.bytes_sent))} / ↓ ${esc(fmtBytesCompact(st.bytes_received))}</dd></div>
    </dl>
    ${w.last_error ? `<p class="alert alert--danger small">${esc(w.last_error)}</p>` : ""}
    <div class="worker-card__actions">
      <button type="button" class="btn btn--sm ${isPaused ? "btn--primary" : ""}" data-worker-action="${isPaused ? "resume" : "pause"}" data-worker-id="${esc(w.worker_id)}">${isPaused ? "Відновити" : "Призупинити"}</button>
      <button type="button" class="btn btn--sm" data-worker-action="recycle" data-worker-id="${esc(w.worker_id)}">Перезапустити Chromium</button>
    </div>
    <form class="worker-card__limits" data-worker-limits-form="${esc(w.worker_id)}" novalidate>
      <label class="field">
        <span>Макс. слотів Chromium</span>
        <input class="input" type="number" name="max_browser_slots" min="1" max="4" value="${esc(curSlots)}" required>
      </label>
      <label class="field">
        <span>Мін. вільної RAM, МіБ</span>
        <input class="input" type="number" name="min_mem_available_mb" min="64" max="4096" value="${esc(curMinMem)}" required>
      </label>
      <button type="submit" class="btn btn--sm">Застосувати ліміти</button>
    </form>
  </article>`;
}

let mobileRows = [];
function renderMobileRelays(mobile) {
  const panel = $("#mobileRelays");
  if (!panel) return;
  panel.hidden = !mobile;
  if (!mobile) return;
  const available = !!mobile.available;
  const devices = $("#mobileDevices");
  const summary = $("#mobileSummary");
  $("#mobileAdd").disabled = !available;
  if (!available) {
    summary.textContent = "Служба телефонів недоступна. Спробуйте оновити стан.";
    devices.replaceChildren();
    mobileRows = [];
    return;
  }
  const rank = d => d.pending ? 0 : d.online ? 1 : d.allowed ? 2 : 3;
  mobileRows = [...(mobile.devices || [])].sort((a, b) => rank(a) - rank(b));
  const pending = mobileRows.filter(d => d.pending).length;
  const online = mobileRows.filter(d => d.online).length;
  const ready = mobileRows.filter(d => d.online && d.network && !d.busy).length;
  summary.innerHTML = `<span class="badge ${pending ? "badge--warn" : ""}">Заявки · ${pending}</span>
    <span class="badge">Онлайн · ${online}</span><span class="badge badge--ok">Готові · ${ready}</span>`;
  if (!mobileRows.length) {
    devices.textContent = "Заявок і підключених телефонів поки немає.";
    return;
  }

  const dayKey = new Date().toISOString().slice(0, 10);
  const bytes = n => esc(fmtBytesCompact(Number(n) || 0));
  const traffic = v => Number(v?.mobile || 0) + Number(v?.wifi || 0);
  const stamp = n => n ? esc(new Date(n * 1000).toLocaleString("uk-UA")) : "—";
  const action = (key, title, kind = "") =>
    `<button type="button" class="btn btn--sm ${kind}" data-phone-action="${key}">${title}</button>`;
  const cards = new Map([...devices.querySelectorAll("article[data-phone]")].map(c => [c.dataset.phone, c]));
  const ordered = mobileRows.map(d => {
    const network = d.network === "WIFI" ? "Wi-Fi" : d.network === "CELL" ? "Мобільна мережа" : "";
    const status = d.pending ? "Нова заявка" : !d.allowed ? "Доступ закрито" : !d.online ?
      (d.last_seen ? "Офлайн" : "Чекаємо підключення") : d.busy ? "Передає дані" : network ? "Готовий" : "Онлайн · очікує";
    const route = network || (d.route === "SAME" ? "Збіг IP з основним проксі" :
      d.route === "UNKNOWN" ? "IP ще не перевірено" : "Мережа ще не вибрана");
    const days = Object.entries(d.days || {}).sort(([a], [b]) => b.localeCompare(a));
    const month = days.reduce((sum, [k, v]) => sum + (k.startsWith(dayKey.slice(0, 7)) ? traffic(v) : 0), 0);
    const daily = days.map(([day, v]) =>
      `<tr><td>${esc(day)}</td><td>${bytes(v.wifi)}</td><td>${bytes(v.mobile)}</td><td>${bytes(v.rx)}</td><td>${bytes(v.tx)}</td></tr>`).join("");
    const label = d.name || d.id;
    const html = `<div class="worker-card__head">
        <div class="worker-card__title"><h3>${esc(label)}</h3>
          <span class="badge ${d.pending ? "badge--warn" : d.online ? "badge--ok" : ""}">${status}</span>
          ${d.online ? `<span class="badge badge--accent">${route}</span>` : ""}</div>
        ${d.name ? `<code class="worker-card__meta">${esc(d.id)}</code>` : ""}
      </div>
      ${d.pending ? `<div class="worker-card__meta">Остання заявка · ${stamp(d.requested_at)}</div>` : `
        <div class="worker-card__meta">${d.online ? "Підключено з" : "Останній зв’язок"} · ${stamp(d.last_seen)}</div>
        <dl class="address-status__facts sweep-stats">
          <div><dt>Сьогодні</dt><dd>${bytes(traffic(d.days?.[dayKey]))}</dd></div>
          <div><dt>За місяць</dt><dd>${bytes(month)}</dd></div>
          <div><dt>Усього для Power API</dt><dd>${bytes(traffic(d))}</dd></div>
          <div><dt>Wi-Fi</dt><dd>${bytes(d.wifi)}</dd></div>
          <div><dt>Мобільна мережа</dt><dd>${bytes(d.mobile)}</dd></div>
          <div><dt>З’єднань із відповіддю</dt><dd>${esc(fmtCount(d.answers || 0))}</dd></div>
        </dl>
        <details><summary>За днями · ${days.length}</summary>
          ${daily ? `<div class="scroll"><table class="grid grid--simple">
            <thead><tr><th>Дата</th><th>Wi-Fi</th><th>Мобільна</th><th>Усі ↓</th><th>Усі ↑</th></tr></thead>
            <tbody>${daily}</tbody></table></div>
            <p class="muted small">Перші дві колонки трафіку — для Power API. Усі ↓ та ↑ враховують мобільні дані застосунку разом із локальним проксі.</p>` : '<p class="muted small">Телефон ще не передав статистику.</p>'}
        </details>`}
      <div class="worker-card__actions">
        ${d.allowed ? action("rename", "Змінити назву") : action("allow", d.pending ? "Підтвердити" : "Відновити доступ", "btn--primary")}
        ${d.allowed || d.pending ? action("revoke", d.pending ? "Відхилити" : "Відкликати доступ", "btn--danger") : ""}
      </div>`;
    const card = cards.get(d.id) || document.createElement("article");
    if (card.rendered !== html) {
      const open = card.querySelector("details")?.open;
      card.className = "card worker-card";
      card.dataset.phone = d.id;
      card.innerHTML = html;
      card.rendered = html;
      if (open && card.querySelector("details")) card.querySelector("details").open = true;
    }
    return card;
  });
  if (ordered.length !== devices.children.length || ordered.some((c, i) => devices.children[i] !== c)) {
    devices.replaceChildren(...ordered);
  }
}

function editMobile(action, device) {
  const dialog = $("#mobileDialog");
  const revoke = action === "revoke";
  const rename = action === "rename";
  $("#mobileForm").dataset.action = action;
  $("#mobileActionTitle").textContent = revoke ? (device.pending ? "Відхилити заявку?" : "Відкликати доступ?") :
    rename ? "Назва телефона" : "Підключити телефон";
  $("#mobileCode").value = device?.id || "";
  $("#mobileCode").readOnly = !!device;
  $("#mobileName").value = device?.name || "";
  $("#mobileNameWrap").hidden = revoke;
  $("#mobileHint").textContent = revoke ? "Доступ буде закрито одразу. Історія збережеться." :
    rename ? "Назву бачитимуть лише адміністратори." :
    "Звірте код із власником. Телефон повторить спробу протягом 5 хвилин.";
  $("#mobileError").hidden = true;
  const ok = $("#mobileConfirm");
  ok.textContent = revoke ? (device.pending ? "Відхилити" : "Відкликати") : rename ? "Зберегти" : "Підтвердити";
  ok.className = revoke ? "btn btn--danger" : "btn btn--primary";
  dialog.showModal();
  (revoke ? $("#mobileCancel") : device ? $("#mobileName") : $("#mobileCode")).focus();
}

async function saveMobile(event) {
  event.preventDefault();
  const dialog = $("#mobileDialog");
  const action = $("#mobileForm").dataset.action;
  const id = $("#mobileCode").value.trim().toLowerCase();
  const name = $("#mobileName").value.trim();
  const ok = $("#mobileConfirm");
  if (ok.disabled) return;
  ok.disabled = true;
  $("#mobileCancel").disabled = true;
  $("#mobileError").hidden = true;
  try {
    await getJSON("/api/admin/workers/mobile", null, {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id, action, name }),
    });
    dialog.close();
    toast(action === "revoke" ? "Доступ закрито" : action === "rename" ? "Назву збережено" : "Телефон підтверджено");
    await loadWorkers({ silent: true });
  } catch (err) {
    $("#mobileError").textContent = err.name === "AbortError" ? "Перевірте стан телефона перед повтором." : err.message;
    $("#mobileError").hidden = false;
  } finally {
    ok.disabled = false;
    $("#mobileCancel").disabled = false;
  }
}

async function loadWorkers({ silent = false } = {}) {
  const summary = $("#workersSummary");
  const empty = $("#workersEmpty");
  const list = $("#workersList");
  if (!summary || !empty || !list) return;
  const req = ++state.workersRequest;
  if (!silent && !list.innerHTML) {
    empty.hidden = false;
    empty.textContent = "Завантаження стану воркерів…";
  }
  try {
    const data = await getJSON("/api/admin/workers");
    if (req !== state.workersRequest) return;
    const m = data.metrics || {};
    summary.innerHTML = [
      `<span class="badge ${data.enabled ? "badge--ok" : ""}">Координатор: ${data.enabled ? "Увімкнено" : "Вимкнено"}</span>`,
      `<span class="badge ${data.online_workers ? "badge--ok" : ""}">Онлайн воркерів: ${esc(data.online_workers || 0)} / ${esc(data.total_workers || 0)}</span>`,
      `<span class="badge ${data.local_browser_running ? "badge--accent" : "badge--ok"}">Локальний Chromium: ${data.local_browser_running ? "активний" : "спить"}</span>`,
      `<span class="badge">Виконано віддалено: ${esc(fmtCount(m.total_completed || 0))}</span>`,
      `<span class="badge">Локальний overflow: ${esc(fmtCount(m.total_overflowed_local || 0))}</span>`,
      m.total_rejected_pressure ? `<span class="badge badge--warn">Відхилено (RAM/Swap): ${esc(fmtCount(m.total_rejected_pressure))}</span>` : "",
    ].filter(Boolean).join(" ");

    renderMobileRelays(data.mobile);
    const workers = data.workers || [];
    if (!workers.length) {
      empty.hidden = false;
      empty.textContent = data.enabled
        ? "Жоден віддалений воркер ще не підключився. Запити виконуються локально на сервері."
        : "Координатор віддалених воркерів вимкнено (POWER_WORKERS_ENABLED=0).";
      list.innerHTML = "";
    } else {
      empty.hidden = true;
      empty.textContent = "";
      list.innerHTML = workers.map(renderWorkerCard).join("");
    }
  } catch (err) {
    if (err.name === "AbortError" || req !== state.workersRequest) return;
    empty.hidden = false;
    empty.textContent = `Не вдалося завантажити стан воркерів: ${err.message}`;
  } finally {
    scheduleWorkersRefresh();
  }
}

async function workerListAction(event) {
  const btn = event.target.closest?.("[data-worker-action]");
  if (!btn || btn.disabled) return;
  const workerId = btn.dataset.workerId;
  const action = btn.dataset.workerAction;
  if (!workerId || !action) return;
  const body = action === "pause"
    ? { paused: true }
    : action === "resume"
      ? { paused: false }
      : { recycle_browser: true };
  btn.disabled = true;
  try {
    await getJSON(`/api/admin/workers/${encodeURIComponent(workerId)}/state`, null, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    toast(action === "pause"
      ? `Воркер ${workerId} призупинено`
      : action === "resume"
        ? `Воркер ${workerId} відновлено`
        : `Надіслано команду перезапуску Chromium на ${workerId}`);
    await loadWorkers({ silent: true });
  } catch (err) {
    if (err.name === "AbortError") return;
    toast(`Помилка керування воркером: ${err.message}`, true);
  } finally {
    btn.disabled = false;
  }
}

async function workerLimitsSubmit(event) {
  const form = event.target.closest?.("[data-worker-limits-form]");
  if (!form) return;
  event.preventDefault();
  const workerId = form.dataset.workerLimitsForm;
  const slots = Number(form.querySelector('input[name="max_browser_slots"]')?.value);
  const minMem = Number(form.querySelector('input[name="min_mem_available_mb"]')?.value);
  if (!Number.isInteger(slots) || slots < 1 || slots > 4 || !Number.isInteger(minMem) || minMem < 64) {
    toast("Перевірте значення лімітів (слоти 1..4, RAM ≥ 64 МіБ).", true);
    return;
  }
  const btn = form.querySelector('button[type="submit"]');
  if (btn) btn.disabled = true;
  try {
    await getJSON(`/api/admin/workers/${encodeURIComponent(workerId)}/state`, null, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ limits: { max_browser_slots: slots, min_mem_available_mb: minMem } }),
    });
    toast(`Ліміти воркера ${workerId} оновлено`);
    await loadWorkers({ silent: true });
  } catch (err) {
    if (err.name === "AbortError") return;
    toast(`Не вдалося оновити ліміти: ${err.message}`, true);
  } finally {
    if (btn) btn.disabled = false;
  }
}

/* ---------- логи запитів до постачальників ---------- */

const LOG_OPERATION_LABEL = {
  schedule: "Графік регіону",
  address_lookup: "Будинки / адреса (AJAX)",
  catalog: "Довідник вулиць",
  fallback_schedule: "Резерв графіка",
  group_lookup: "Пошук черги (YASNO)",
  healthcheck: "Перевірка проксі",
  proxy_pool_scan: "Оновлення пулу UA-проксі",
  proxy_transport: "Транспорт проксі",
};

const LOG_CHANNEL_LABEL = {
  direct: "Прямий",
  proxy: "Через проксі",
  proxyhub: "ProxyHub",
  "remote-worker": "Віддалений воркер",
  fallback: "Резерв (GitHub)",
};

const LOG_STATUS_META = {
  ok: { label: "Успішно", cls: "badge--ok" },
  retry: { label: "Повтор / Проксі", cls: "badge--accent" },
  error: { label: "Помилка", cls: "badge--danger" },
};

function sourceTitle(sourceId) {
  if (!sourceId) return "—";
  if (sourceId === "proxy") return "Проксі (ipify)";
  const found = state.sources.find((s) => s.id === sourceId);
  return found ? `${found.name} (${found.id})` : sourceId;
}

function reserveAddressStats(items) {
  const retries = items.filter(item => item.operation === "address_lookup" && item.attempt === "2/2");
  if (!retries.length) return "";
  const ok = retries.filter(item => item.status === "ok").length;
  const seconds = retries.reduce((sum, item) => sum + (Number(item.duration_ms) || 0), 0) / 1000;
  return `<span class="badge">Резервні перевірки адрес у показаних записах · ${ok} з ${retries.length} успішні · разом ${seconds.toFixed(1)} с</span>`;
}

function renderProviderLogsSummary(summary, items) {
  const box = $("#logsSummary");
  if (!box) return;
  if (!summary || !summary.total) {
    box.innerHTML = "";
    return;
  }
  box.innerHTML = [
    `<span class="badge">Усього записів: ${esc(summary.total)}</span>`,
    `<span class="badge badge--ok">Успішних: ${esc(summary.ok_count)}</span>`,
    summary.retry_count ? `<span class="badge badge--accent">Повторів / переходів на проксі: ${esc(summary.retry_count)}</span>` : "",
    summary.error_count ? `<span class="badge badge--danger">Помилок: ${esc(summary.error_count)}</span>` : "",
    `<span class="badge">Прямий канал: ${esc(summary.direct_count)}</span>`,
    `<span class="badge">Через проксі: ${esc(summary.proxy_count)} (OK: ${esc(summary.proxy_ok_count)}, збоїв: ${esc(summary.proxy_error_count)})</span>`,
    summary.fallback_count ? `<span class="badge">Резерв: ${esc(summary.fallback_count)}</span>` : "",
    reserveAddressStats(items),
  ].filter(Boolean).join(" ");
}

function renderProviderLogRow(item) {
  const statusMeta = LOG_STATUS_META[item.status] || { label: item.status || "—", cls: "" };
  const channelLabel = LOG_CHANNEL_LABEL[item.channel] || item.channel || "—";
  const transportLabel = item.transport === "browser" ? "Браузер" : item.transport === "http" ? "HTTP" : (item.transport || "—");
  const protoInfo = item.proxy_protocol ? ` · ${item.proxy_protocol}` : "";
  const proxyHost = item.proxy_server ? `<div class="muted small mono">${esc(item.proxy_server)}</div>` : "";
  const attemptInfo = item.attempt ? `<div class="muted small">спроба: ${esc(item.attempt)}</div>` : "";
  const duration = item.duration_ms != null ? `${Math.round(Number(item.duration_ms))} мс` : "—";
  const codeBadge = item.error_code ? `<span class="tag">${esc(item.error_code)}</span> ` : "";
  const reasonLine = item.reason ? `<div>${esc(item.reason)}</div>` : "";
  let errorHtml = "";
  if (item.error) {
    const errText = String(item.error);
    if (errText.length > 140) {
      errorHtml = `<details class="value-details"><summary>${codeBadge}${esc(errText.slice(0, 120))}…</summary><pre class="code">${esc(errText)}</pre></details>`;
    } else {
      errorHtml = `<div class="muted small">${codeBadge}<code>${esc(errText)}</code></div>`;
    }
  } else if (item.error_code) {
    errorHtml = `<div>${codeBadge}</div>`;
  }
  return `<tr>
    <td class="nowrap"><div>${esc(fmtTime(item.timestamp))}</div><div class="muted small">${esc(fmtAgo(item.timestamp))}</div></td>
    <td><div><strong>${esc(sourceTitle(item.source_id))}</strong></div><div class="muted small">${esc(LOG_OPERATION_LABEL[item.operation] || item.operation || "—")}${item.purpose === "sweep" ? " · обхід вулиць" : ""}</div></td>
    <td><div><span class="badge${["proxy", "proxyhub", "remote-worker"].includes(item.channel) ? " badge--accent" : ""}">${esc(channelLabel)} · ${esc(transportLabel)}${esc(protoInfo)}</span></div>${proxyHost}${attemptInfo}</td>
    <td class="nowrap"><span class="badge ${statusMeta.cls}">${esc(statusMeta.label)}</span></td>
    <td class="nowrap mono">${esc(duration)}</td>
    <td class="wrap"><div class="mono small muted">${esc(item.target || "")}</div>${reasonLine}${errorHtml}</td>
  </tr>`;
}

const LOG_FILTER_COMBOS = [
  { wrap: "#logsScopeWrap", menu: "#logsScope", summary: "#logsScopeSummary" },
  { wrap: "#logsChannelWrap", menu: "#logsChannel", summary: "#logsChannelSummary" },
  { wrap: "#logsStatusWrap", menu: "#logsStatus", summary: "#logsStatusSummary" },
  { wrap: "#logsOperationWrap", menu: "#logsOperation", summary: "#logsOperationSummary" },
];

function updateMultiComboSummary(menuSelector, summarySelector) {
  const menu = $(menuSelector);
  const summary = $(summarySelector);
  if (!menu || !summary) return;
  const placeholder = summary.dataset?.placeholder || "усі";
  if (typeof menu.querySelectorAll !== "function") return;
  const allInputs = [...menu.querySelectorAll('input[type="checkbox"]')];
  const checked = [...menu.querySelectorAll('input[type="checkbox"]:checked')];
  if (!checked.length) {
    summary.textContent = placeholder;
    summary.title = "";
    summary.classList?.remove("has-selection");
    return;
  }
  const labels = checked.map((input) => input.parentElement?.querySelector("span")?.textContent?.trim() || input.value);
  if (allInputs.length > 1 && checked.length === allInputs.length) {
    summary.textContent = `Усі (${checked.length})`;
  } else if (labels.length === 1) {
    summary.textContent = labels[0];
  } else if (labels.length === 2) {
    summary.textContent = `${labels[0]}, ${labels[1]}`;
  } else {
    summary.textContent = `${labels[0]} (+${labels.length - 1})`;
  }
  summary.title = labels.join(", ");
  summary.classList?.add("has-selection");
}

function checkedFilterValues(containerSelector) {
  const box = $(containerSelector);
  if (!box) return "";
  if (typeof box.querySelectorAll === "function") {
    const checked = [...box.querySelectorAll('input[type="checkbox"]:checked')].map((el) => el.value).filter(Boolean);
    return checked.join(",");
  }
  return box.value || "";
}

function resetProviderLogFilters() {
  for (const { wrap, menu, summary } of LOG_FILTER_COMBOS) {
    const box = $(menu);
    if (box && typeof box.querySelectorAll === "function") {
      for (const input of box.querySelectorAll('input[type="checkbox"]')) input.checked = false;
    }
    const details = $(wrap);
    if (details) details.open = false;
    updateMultiComboSummary(menu, summary);
  }
  loadProviderLogs();
}

async function loadProviderLogs({ silent = false } = {}) {
  const table = $("#logsTable");
  const empty = $("#logsEmpty");
  if (!table || !empty) return;
  const request = ++state.logsRequest;
  if (!silent && !table.innerHTML) {
    empty.hidden = false;
    empty.textContent = "Завантаження…";
  }
  const params = {
    sources: checkedFilterValues("#logsScope"),
    channel: checkedFilterValues("#logsChannel"),
    status: checkedFilterValues("#logsStatus"),
    operation: checkedFilterValues("#logsOperation"),
    limit: 200,
  };
  try {
    const data = await getJSON("/api/admin/proxy/logs", params);
    if (request !== state.logsRequest) return;
    const items = data.logs || [];
    renderProviderLogsSummary(data.summary, items);
    empty.hidden = items.length > 0;
    empty.textContent = items.length ? "" : "За вибраними фільтрами записів немає.";
    table.innerHTML = items.length
      ? `<thead><tr>
          <th>Коли</th><th>Джерело / Операція</th><th>Канал і спосіб</th><th>Статус</th><th>Час</th><th>Ціль / Причина / Деталі помилки</th>
        </tr></thead><tbody>${items.map(renderProviderLogRow).join("")}</tbody>`
      : "";
  } catch (err) {
    if (err.name === "AbortError" || request !== state.logsRequest) return;
    empty.hidden = false;
    empty.textContent = `Помилка завантаження логів: ${err.message}`;
  }
}

async function clearProviderLogs() {
  const btn = $("#logsClearBtn");
  if (btn) btn.disabled = true;
  try {
    const sources = checkedFilterValues("#logsScope");
    await getJSON("/api/admin/proxy/logs", { sources, scope: sources ? "source" : "all" }, { method: "DELETE" });
    toast(sources ? "Логи вибраних джерел очищено" : "Оперативний буфер логів очищено");
    await loadProviderLogs();
  } catch (err) {
    if (err.name === "AbortError") return;
    toast(`Не вдалося очистити логи: ${err.message}`, true);
  } finally {
    if (btn) btn.disabled = false;
  }
}

/* ---------- обхід вулиць ---------- */

/* Два незалежні фонові завдання кожного джерела з адресним пошуком (ДТЕК і регіональні
   постачальники з відкритим довідником): «all» періодично перечитує весь
   довідник, «missing» — лише вулиці без збережених будинків. Стан — дешевий GET
   /api/admin/street-sweep (кешовані лічильники всіх джерел одразу), дії — POST/PATCH
   /api/admin/street-sweep/{джерело}/{завдання}: сервіс лише змінює завдання й ніколи
   не чекає на постачальника. */

const SWEEP_MODES = ["all", "missing"];
const SWEEP_MODE_LABEL = { all: "Усі вулиці довідника", missing: "Вулиці без даних" };
// Лише повні id: tests/test_markup.cjs перевіряє, що кожен «#…» є в admin.html.
const SWEEP_IDS = {
  all: {
    state: "#sweepAllState", phase: "#sweepAllPhase", status: "#sweepAllStatus", form: "#sweepAllForm",
    delay: "#sweepAllDelay", period: "#sweepAllPeriod", proxy: "#sweepAllProxy",
    start: "#sweepAllStart", pause: "#sweepAllPause", save: "#sweepAllSave", hint: "#sweepAllHint",
  },
  missing: {
    state: "#sweepMissingState", phase: "#sweepMissingPhase", status: "#sweepMissingStatus", form: "#sweepMissingForm",
    delay: "#sweepMissingDelay", period: "#sweepMissingPeriod", proxy: "#sweepMissingProxy",
    start: "#sweepMissingStart", pause: "#sweepMissingPause", save: "#sweepMissingSave", hint: "#sweepMissingHint",
  },
};
const SWEEP_STATE_META = {
  idle: { label: "Не запущено", cls: "" },
  running: { label: "Триває", cls: "badge--ok" },
  waiting: { label: "Очікує наступного проходу", cls: "badge--accent" },
  paused: { label: "Призупинено", cls: "badge--warn" },
};
/* Поруч зі станом: що саме робить завдання (phase) або чому воно стоїть (paused_reason). */
const SWEEP_PHASE_LABEL = {
  // Після запуску сервісу: побудова інтеграційної проєкції й POWER_STREET_SWEEP_STARTUP_DELAY.
  starting: "чекає завершення запуску сервісу",
  requesting: "запит до постачальника",
  pacing: "пауза між запитами",
  provider_paused: "спільна пауза джерела після помилки постачальника",
  // Власна пауза обходу після збоїв його запитів; звичайного опитування вона не стосується.
  backoff: "власна пауза обходу після збоїв постачальника",
  proxy_session: "сесія джерела працює через проксі; обхід чекає й раз на 30 хв пробує прямий канал",
  waiting_catalog: "чекає на довідник вулиць",
};
const SWEEP_PAUSED_REASON = {
  operator: "оператором",
  provider_failures: "автоматично через збої постачальника",
  source_disabled: "опитування джерела вимкнено",
};
/* Вид збою вулиці. Пояснення дає сервіс; підпис потрібен лише технічному тексту без
   нього (тайм-аут з’єднання тощо). Збої постачальника й самого обходу — червоні, решта
   стосується самої вулиці, і її перевірять знову пізніше. */
const SWEEP_ERROR_KIND = {
  protection: "захисна сторінка постачальника",
  non_json: "відповідь не у форматі JSON",
  transport: "збій з’єднання",
  error: "внутрішня помилка обходу",
  result_false: "постачальник відмовив",
  empty: "порожній перелік будинків",
  malformed: "некоректна відповідь",
  invalid_buildings: "некоректні дані будинків",
  not_in_catalog: "вулиці вже немає в довіднику",
};
const SWEEP_DANGER_ERRORS = new Set(["protection", "non_json", "transport", "error"]);
// Основна кнопка форми: [дія, підпис] для стану завдання.
const SWEEP_PRIMARY = {
  idle: ["start", "Запустити"], paused: ["resume", "Відновити"],
  waiting: ["restart", "Почати прохід зараз"], running: [null, "Обхід триває"],
};
const SWEEP_BUSY_LABEL = { start: "Запуск…", restart: "Запуск…", resume: "Відновлення…", pause: "Призупинення…", save: "Збереження…" };
const SWEEP_DONE = {
  start: "Обхід запущено", restart: "Новий прохід розпочато", resume: "Обхід відновлено",
  pause: "Обхід призупинено. Поточна вулиця завершиться, прогрес збережено.", save: "Параметри обходу застосовано",
};
const SWEEP_FAILED = {
  start: "запустити обхід", restart: "почати новий прохід", resume: "відновити обхід",
  pause: "призупинити обхід", save: "застосувати параметри",
};
/* Межі сервісу, поки огляд ще не отримано; далі діють limits із відповіді. */
const SWEEP_LIMITS = {
  min_delay_seconds: 2, max_delay_seconds: 600,
  min_period_seconds: { all: 3600, missing: 0 }, max_period_seconds: 30 * 86400,
};
const SWEEP_REFRESH_MS = 5000;

function fmtCount(value) {
  return Number(value || 0).toLocaleString("uk-UA");
}

/* Скільки секунд лишилося до моменту за годинником сервісу; null — моменту немає. */
function secondsUntil(iso) {
  const at = Date.parse(iso || "");
  return Number.isFinite(at) ? Math.max(0, Math.round((at - clock.now()) / 1000)) : null;
}

/* 45 → «45 с», 7800 → «2 год 10 хв», 266400 → «3 дн. 2 год»: прохід області триває днями. */
function fmtSweepDuration(secs) {
  const value = Math.max(0, Math.round(Number(secs) || 0));
  if (value < 86400) return fmtCountdown(value);
  const hours = Math.round(value / 3600);
  return hours % 24 ? `${Math.floor(hours / 24)} дн. ${hours % 24} год` : `${hours / 24} дн.`;
}

/* Період завдання в годинах для поля: 86400 → 24, 5400 → 1.5. */
function sweepHours(seconds) {
  return Number((Number(seconds || 0) / 3600).toFixed(4));
}

function sweepPercent(progress) {
  return progress?.total ? Math.min(100, Math.floor((progress.done * 100) / progress.total)) : 0;
}

/* Київ: «вул. Хрещатик»; область: «с. Гора, вул. Центральна» або «с. Гора, без назви вулиці». */
function sweepStreetLabel(item) {
  const street = item?.street || (item?.settlement ? "без назви вулиці" : "");
  return [item?.settlement, street].filter(Boolean).join(", ") || "—";
}

function sweepErrorText(item) {
  const kind = SWEEP_ERROR_KIND[item?.kind] || "";
  const message = String(item?.message ?? "").trim();
  if (!message) return kind || "невідома помилка";
  return kind && !/[а-яієїґ]/i.test(message) ? `${message} (${kind})` : message;
}

function sweepSourceStatus(sourceId = state.source) {
  return state.sweep?.sources?.find((item) => item.source_id === sourceId) || null;
}

/* Керувати можна лише доступним джерелом і лише коли обхід увімкнено в сервісі. */
function sweepAvailable(source) {
  return !!source?.available && state.sweep?.enabled !== false;
}

/* Причину називає сервіс (не ДТЕК, опитування вимкнено, обхід вимкнено); тут — лише запасний текст. */
function sweepUnavailableReason(source) {
  return source?.unavailable_reason || (state.sweep?.enabled === false
    ? "Обхід вулиць вимкнено в конфігурації сервісу (POWER_STREET_SWEEP_ENABLED=0)" : "Обхід вулиць для цього джерела недоступний");
}

function sweepLimits() {
  return { ...SWEEP_LIMITS, ...(state.sweep?.limits || {}) };
}

/* [мінімум, максимум] періоду завдання в годинах. */
function sweepPeriodRange(mode, limits = sweepLimits()) {
  const min = limits.min_period_seconds?.[mode] ?? SWEEP_LIMITS.min_period_seconds[mode];
  return [min / 3600, limits.max_period_seconds / 3600];
}

function sweepStateMeta(source, job) {
  if (!state.sweep) return { label: "Завантаження…", cls: "" };
  if (!sweepAvailable(source) || !job) return { label: "Недоступно", cls: "" };
  if (job.state === "running" && ["provider_paused", "backoff"].includes(job.phase)) {
    return { label: "Чекає на постачальника", cls: "badge--danger" };
  }
  if (job.state === "paused" && job.paused_reason === "provider_failures") return { label: "Призупинено", cls: "badge--danger" };
  // Стан, якого сторінка не знає (новіший сервіс), — як є, без дій, а не «Не запущено».
  return Object.hasOwn(SWEEP_STATE_META, job.state ?? "") ? SWEEP_STATE_META[job.state]
    : { label: String(job.state ?? "").trim() || "Стан невідомий", cls: "" };
}

/* [дія, підпис] основної кнопки; стан, якого сторінка не знає, дії не має. */
function sweepPrimary(job) {
  return Object.hasOwn(SWEEP_PRIMARY, job?.state ?? "") ? SWEEP_PRIMARY[job.state] : [null, SWEEP_PRIMARY.idle[1]];
}

function sweepPhaseText(job) {
  if (job?.state === "running") return SWEEP_PHASE_LABEL[job.phase] || "";
  if (job?.state === "paused") return SWEEP_PAUSED_REASON[job.paused_reason] || "";
  return "";
}

/* Покриття довідника вибраного джерела: скільки вулиць уже мають перелік будинків. */
function sweepCatalogHTML(source) {
  const catalog = source?.catalog;
  const badges = !catalog ? [sweepAvailable(source) ? '<span class="badge badge--warn">Довідник вулиць ще не завантажено</span>' : ""] : [
    `<span class="badge">Вулиць у довіднику: ${esc(fmtCount(catalog.streets_total))}</span>`,
    `<span class="badge badge--ok">З даними: ${esc(fmtCount(catalog.streets_with_data))}</span>`,
    catalog.streets_without_data ? `<span class="badge badge--warn">Без даних: ${esc(fmtCount(catalog.streets_without_data))}</span>` : "",
    catalog.never_attempted ? `<span class="badge">Ніколи не перевірялись: ${esc(fmtCount(catalog.never_attempted))}</span>` : "",
    catalog.failed_without_data ? `<span class="badge badge--danger">Остання спроба невдала: ${esc(fmtCount(catalog.failed_without_data))}</span>` : "",
    catalog.covered_streets ? '<span class="badge badge--accent" title="Вулиці з активними підписками або спостереженнями інтеграцій: їх оновлює звичайне опитування, а обхід пропускає">'
      + `Під регулярним опитуванням: ${esc(fmtCount(catalog.covered_streets))}</span>` : "",
    catalog.houses_known != null ? `<span class="badge">Відомих будинків: ${esc(fmtCount(catalog.houses_known))}</span>` : "",
  ];
  if (sweepAvailable(source) && source.requests_per_hour > 0) {
    badges.push(`<span class="badge">Заплановано ≈ ${esc(fmtCount(Math.round(source.requests_per_hour)))} запитів/год</span>`);
  }
  if (catalog?.counted_at) badges.push(`<span>пораховано ${esc(fmtShortTime(catalog.counted_at))}</span>`);
  return badges.filter(Boolean).join(" ") + sweepCatalogCollectionHTML(source);
}

/* Регіональні постачальники (не ДТЕК): довідник адрес збирає сам сервіс; оператор може оновити його зараз. */
function sweepCatalogCollectionHTML(source) {
  const collection = source?.catalog_collection;
  if (!collection) return "";
  const parts = [];
  if (collection.running) parts.push('<span class="badge badge--accent">Довідник адрес збирається…</span>');
  else if (collection.last_success_at) parts.push(`<span>довідник зібрано ${esc(fmtShortTime(collection.last_success_at))}</span>`);
  if (!collection.running && collection.last_error) {
    parts.push(`<span class="badge badge--danger">Довідник не зібрано: ${esc(collection.last_error)}</span>`);
  }
  if (!collection.automatic) parts.push('<span class="muted small">автоматичне збирання вимкнено (POWER_REGIONAL_CATALOG_INTERVAL=0)</span>');
  if (source.enabled) {
    parts.push(`<button type="button" class="btn btn--sm" data-sweep-catalog="${esc(source.source_id)}"`
      + `${collection.running || state.sweepBusy ? " disabled" : ""}>Оновити довідник адрес</button>`);
  }
  return ` ${parts.join(" ")}`;
}

/* Збирання триває у фоні: відповідь — новий стан джерела, далі його оновлює loadSweep. */
async function refreshSweepCatalog(event) {
  const id = event.target.closest?.("[data-sweep-catalog]")?.dataset.sweepCatalog;
  if (!id || id !== state.source || state.sweepBusy) return;
  const controller = state.controller;
  state.sweepBusy = { mode: null, action: "catalog" };
  renderSweep();
  try {
    const data = await getJSON(`/api/admin/street-sweep/${encodeURIComponent(id)}/catalog`, null, { method: "POST" });
    if (controller !== state.controller) return;
    state.sweepRequest += 1;
    applySweepSource(data);
    toast("Збирання довідника адрес запущено у фоні");
  } catch (err) {
    if (err.name === "AbortError" || controller !== state.controller) return;
    toast(`Не вдалося оновити довідник адрес: ${fetchErrorText(err)}`, true);
  } finally {
    if (controller === state.controller) {
      state.sweepBusy = null;
      renderSweep();
      scheduleSweepRefresh();
    }
  }
}

function sweepGroupHTML(source) {
  const group = source?.group_sweep;
  if (source?.source_id !== "dtek-kyiv" || !group) return "";
  const labels = { idle: "Не запущено", running: "Триває", waiting: group.next_pass_at ? "Очікує наступного проходу" : "Очікує завдання",
    paused: "Призупинено", disabled: "Вимкнено" };
  const phases = { waiting_catalog: "очікує довідник вулиць", requesting: "опитує адреси",
    backoff: "чекає після помилки YASNO", starting: "готується до запуску" };
  const label = group.enabled === false ? labels.disabled : (labels[group.state] || "Стан оновлюється");
  const parts = [`<p><strong>Додаткова перевірка груп Києва (YASNO)</strong>: ${esc(label)}`
    + `${group.state === "running" && phases[group.phase] ? ` · ${esc(phases[group.phase])}` : ""}.</p>`];
  if (group.pass_started_at) {
    parts.push(`<p class="small">Прохід з ${esc(fmtShortTime(group.pass_started_at))}`
      + `${group.pass_finished_at ? ` до ${esc(fmtShortTime(group.pass_finished_at))}` : ""}.</p>`);
  }
  const facts = [["Пройдено вулиць", group.streets_done], ["Перевірено будинків", group.houses_checked],
    ["Отримано груп", group.groups_found], ["Помилок", group.errors]];
  parts.push(`<dl class="address-status__facts sweep-stats">${facts
    .map(([name, value]) => `<div><dt>${name}</dt><dd>${esc(fmtCount(value ?? 0))}</dd></div>`).join("")}</dl>`);
  const coverage = group.coverage;
  if (coverage) {
    if (coverage.total_streets != null) {
      const taskContribution = Math.max(0, Math.min(100, Number(coverage.task_contribution_percent) || 0));
      const tasks = [["Вулиць виконав ДТЕК", coverage.dtek_streets], ["Вулиць виконав YASNO", coverage.yasno_streets],
        ["Виконано вулиць разом", coverage.total_streets]];
      parts.push(`<p class="small"><strong>Внесок в обхід: ${esc(fmtCount(taskContribution))}% виконаних вулиць — YASNO.</strong></p>`);
      parts.push(`<dl class="address-status__facts sweep-stats">${tasks
        .map(([name, value]) => `<div><dt>${name}</dt><dd>${esc(fmtCount(value ?? 0))}</dd></div>`).join("")}</dl>`);
      parts.push('<p class="small">Успішно виконані унікальні вулиці поточного проходу; повтори однієї вулиці враховано один раз.</p>');
    }
    const counts = [["Будинків ДТЕК", coverage.dtek_houses], ["Довідкових YASNO", coverage.yasno_houses],
      ["Спільних", coverage.shared_houses], ["Лише YASNO", coverage.yasno_only_houses], ["Разом у базі", coverage.total_houses]];
    const contribution = Math.max(0, Math.min(100, Number(coverage.contribution_percent) || 0));
    parts.push(`<p class="small"><strong>Покриття довідника · внесок YASNO: ${esc(fmtCount(contribution))}% будинків, доступних лише завдяки YASNO.</strong></p>`);
    parts.push(`<dl class="address-status__facts sweep-stats">${counts
      .map(([name, value]) => `<div><dt>${name}</dt><dd>${esc(fmtCount(value ?? 0))}</dd></div>`).join("")}</dl>`);
    parts.push('<p class="small">Внесок = будинки лише з довідковою групою YASNO / усі унікальні будинки обох джерел. '
      + `Дані спільних будинків враховано один раз.${coverage.counted_at ? ` Пораховано ${esc(fmtShortTime(coverage.counted_at))}.` : ""}</p>`);
  }
  if (group.state === "running" && group.current) {
    parts.push(`<p class="small">Зараз опитується: <strong>${esc(group.current.street || "")}`
      + `${group.current.building ? `, ${esc(group.current.building)}` : ""}</strong>.</p>`);
  } else if (group.cursor_street) {
    parts.push(`<p class="small">Збережений прогрес: ${esc(group.cursor_street)}`
      + `${group.cursor_building ? `, ${esc(group.cursor_building)}` : ""}.</p>`);
  }
  if (group.state === "waiting" && group.next_pass_at) {
    parts.push(`<p class="small">Наступний прохід: ${esc(fmtTime(group.next_pass_at))}.</p>`);
  }
  if (group.last_error) parts.push(`<p class="small">Остання помилка YASNO: ${esc(group.last_error)}</p>`);
  parts.push('<p class="small">Працює паралельно з ДТЕК; має власний перемикач і паузу між запитами. '
    + "Вулиці діляться між двома виконавцями поточного обходу; неповні результати YASNO перевіряє ДТЕК. "
    + "Групи YASNO зберігаються як довідкові, з позначкою походження; підтвердження ДТЕК і ручні налаштування мають перевагу.</p>");
  return `<div class="alert alert--info" aria-label="Додаткова перевірка груп Києва">${parts.join("")}</div>`;
}

/* Обмеження постачальника та незалежна додаткова перевірка груп Києва. */
function sweepProviderHTML(source) {
  const provider = source?.provider_state;
  const alerts = [sweepGroupHTML(source)];
  if (!provider || !sweepAvailable(source)) return alerts.join("");
  // Призупинене завдання саме не продовжиться: його відновлює оператор.
  const running = SWEEP_MODES.some((mode) => source.jobs?.[mode]?.state === "running");
  if (provider.paused) {
    const wait = secondsUntil(provider.resume_at) ?? Math.max(0, Math.round(provider.paused_for_seconds || 0));
    // Спільний запобіжник вмикають збої звичайних перевірок; він відкладає автоматичні перевірки й обхід,
    // а ручні перевірки й запити будинків — ні.
    alerts.push(`<p class="alert alert--warn">Постачальник тимчасово не відповідає${provider.last_error ? ` (${esc(provider.last_error)})` : ""}. `
      + `Автоматичні перевірки адрес і обхід джерела відкладено${provider.resume_at ? ` до ${esc(fmtTime(provider.resume_at))}` : ""}${wait ? ` — ще ${esc(fmtSweepDuration(wait))}` : ""}.`
      + `${running ? " Обхід продовжиться автоматично." : ""}</p>`);
  }
  const backoff = secondsUntil(provider.backoff_until);
  if (backoff) {
    alerts.push(`<p class="alert alert--warn">Обхід чекає після збоїв постачальника: до ${esc(fmtTime(provider.backoff_until))} `
      + `— ще ${esc(fmtSweepDuration(backoff))}. Це власна пауза обходу: звичайне опитування адрес вона не зупиняє.</p>`);
  }
  if (provider.slowdown > 1) {
    alerts.push(`<p class="alert alert--info">Обхід сповільнено ×${esc(fmtCount(provider.slowdown))}: паузи між запитами збільшено після збоїв постачальника`
      + `${provider.consecutive_failures ? ` (поспіль: ${esc(fmtCount(provider.consecutive_failures))})` : ""}. `
      + "Кожні 10 успішних запитів поспіль удвічі зменшують сповільнення.</p>");
  }
  if (provider.using_proxy) {
    alerts.push('<p class="alert alert--info">Сесія джерела зараз працює через резервний проксі. '
      + "Завдання без дозволу на проксі чекають і раз на 30 хв пробують прямий канал.</p>");
  }
  return alerts.join("");
}

function sweepPassText(pass) {
  const streets = pass.done < pass.total ? `вулиць ${fmtCount(pass.done)} з ${fmtCount(pass.total)}` : `вулиць ${fmtCount(pass.done)}`;
  return [`${fmtShortTime(pass.started_at)} – ${fmtShortTime(pass.finished_at)}`, streets, `успішно ${fmtCount(pass.ok)}`,
    `помилок ${fmtCount(pass.errors)}`, `пропущено ${fmtCount(pass.skipped)}`, `будинків ${fmtCount(pass.houses_found)}`,
    `нових будинків ${fmtCount(pass.new_houses)}`, `нових вулиць з даними ${fmtCount(pass.new_streets_with_data)}`].join(" · ");
}

/* Блок стану завдання трьома частинами: до списку «Останні помилки», сам список і після нього. */
function sweepJobStatusParts(job, source, mode = job.mode) {
  const parts = [];
  // Обхід недоступний (вимкнено в конфігурації сервісу чи джерело вимкнено): збережене завдання
  // стоїть, тож лише його проходи — без пауз, прогнозу, наступних запитів і проходів.
  const live = sweepAvailable(source);
  // Завершений прохід може бути водночас поточним і попереднім: показуємо його один раз. Поточний
  // прохід (без finished_at) показуємо завжди, навіть якщо попередній почався в ту саму секунду.
  const progress = job.progress?.finished_at && job.progress.started_at === job.last_pass?.started_at
    && job.progress.finished_at === job.last_pass?.finished_at ? null : job.progress;
  // Прохід щойно почався й вулиці ще не пораховано: замість нульових лічильників — пояснення.
  const counting = live && job.state === "running" && !progress?.total && !progress?.done;
  if (counting) {
    parts.push('<p class="small muted">Готуємо перелік вулиць…</p>');
  } else if (progress) {
    const percent = sweepPercent(progress);
    const since = `прохід з ${fmtShortTime(progress.started_at)}${progress.finished_at ? ` до ${fmtShortTime(progress.finished_at)}` : ""}`;
    parts.push(progress.total
      ? `<div class="sweep-progress"><progress max="${esc(progress.total)}" value="${esc(Math.min(progress.done, progress.total))}" aria-label="Прогрес проходу">${percent}%</progress>`
        + `<span>${esc(fmtCount(progress.done))} з ${esc(fmtCount(progress.total))} · ${percent}% · ${esc(since)}</span></div>`
      : `<p class="small muted">${esc(since)}</p>`);
    const facts = [["Успішно", progress.ok], ["Помилок", progress.errors], ["Пропущено", progress.skipped],
      ["Збоїв постачальника", progress.provider_failures], ["Знайдено будинків", progress.houses_found],
      ["З відомою чергою", progress.houses_with_groups], ["Нових будинків", progress.new_houses],
      ["Нових вулиць з даними", progress.new_streets_with_data]];
    if (progress.total || progress.done) {
      parts.push(`<dl class="address-status__facts sweep-stats">${facts
        .map(([label, value]) => `<div><dt>${esc(label)}</dt><dd>${esc(fmtCount(value))}</dd></div>`).join("")}</dl>`);
    }
  }
  if (job.current) {
    parts.push(`<p class="small">${job.state === "running" ? "Зараз опитується" : "Завершується запит"}: `
      + `<strong>${esc(sweepStreetLabel(job.current))}</strong> · з ${esc(fmtTime(job.current.started_at))}</p>`);
  }
  if (live && job.state === "running") {
    const delay = Number(job.settings?.delay_seconds) || 0;
    const effective = Number(job.effective_delay_seconds) || delay;
    const next = secondsUntil(job.next_request_at);
    const pacing = [`Пауза між запитами ${fmtCount(delay)} с`];
    if (effective > delay + 0.05) {
      pacing.push(`фактично ${fmtCount(Math.round(effective * 10) / 10)} с${source?.provider_state?.slowdown > 1 ? " через збої постачальника" : ""}`);
    }
    if (next) pacing.push(`наступний запит через ${fmtSweepDuration(next)}`);
    parts.push(`<p class="small muted">${esc(pacing.join(" · "))}</p>`);
    if (job.eta_seconds != null) {
      parts.push(`<p class="small">Залишилось ≈ ${esc(fmtSweepDuration(job.eta_seconds))}`
        + `${job.estimated_finish_at ? ` · орієнтовне завершення ${esc(fmtShortTime(job.estimated_finish_at))}` : ""}</p>`);
    }
    // Прохід «Усіх вулиць» довший за період: проходи йдуть один за одним, без очікування.
    const period = Number(job.settings?.period_seconds) || 0;
    const duration = (clock.now() - Date.parse(job.progress?.started_at || "")) / 1000 + Number(job.eta_seconds);
    if (mode === "all" && job.eta_seconds != null && period > 0 && duration > period) {
      parts.push(`<p class="alert alert--warn">Прохід займе ≈ ${esc(fmtSweepDuration(duration))} — довше за період `
        + `${esc(fmtCount(sweepHours(period)))} год: наступний почнеться одразу після нього.</p>`);
    }
  }
  if (live && job.state === "waiting" && job.next_pass_at) {
    const wait = secondsUntil(job.next_pass_at);
    parts.push(`<p class="small">Наступний прохід: ${esc(fmtShortTime(job.next_pass_at))}${wait ? ` (через ${esc(fmtSweepDuration(wait))})` : ""}</p>`);
  }
  if (job.state === "paused" && job.paused_reason === "provider_failures") {
    parts.push('<p class="alert alert--danger">Обхід призупинено автоматично: постачальник кілька разів поспіль не відповів або повернув захисну сторінку. '
      + `Звичайне опитування адрес це не зупиняє.${live ? " Перевірте вкладку «Логи запитів» і натисніть «Відновити», коли постачальник знову відповідатиме." : ""}</p>`);
  }
  if (job.last_error) {
    const tone = SWEEP_DANGER_ERRORS.has(job.last_error.kind) ? "alert--danger" : "alert--warn";
    parts.push(`<p class="alert ${tone}">Остання помилка · ${esc(fmtShortTime(job.last_error.at))} · `
      + `${esc(sweepStreetLabel(job.last_error))}: ${esc(sweepErrorText(job.last_error))}</p>`);
  }
  // Список «Останні помилки» — окрема частина: незмінений список оновлення не чіпає (paintSweepStatus).
  const before = parts.splice(0).join("");
  const recent = Array.isArray(job.recent_errors) ? job.recent_errors : [];
  const errors = recent.length > 1
    ? `<details class="value-details" data-key="errors"><summary>Останні помилки (${recent.length})</summary><ul class="sweep-errors">`
      + recent.map((item) => `<li><time>${esc(fmtShortTime(item.at))}</time> ${esc(sweepStreetLabel(item))}: ${esc(sweepErrorText(item))}</li>`).join("")
      + "</ul></details>"
    : "";
  if (job.last_pass) parts.push(`<p class="small muted">Попередній прохід: ${esc(sweepPassText(job.last_pass))}</p>`);
  const totals = job.totals;
  if (totals?.requests) {
    parts.push(`<p class="small muted">Від першого запуску: ${esc([`запитів ${fmtCount(totals.requests)}`, `успішно ${fmtCount(totals.ok)}`,
      `помилок ${fmtCount(totals.errors)}`, `будинків ${fmtCount(totals.houses)}`, `нових будинків ${fmtCount(totals.new_houses)}`].join(" · "))}</p>`);
  }
  return { before, errors, after: parts.join("") };
}

function sweepJobBadge(source, job) {
  const meta = sweepStateMeta(source, job);
  const extra = !sweepAvailable(source) || !job ? ""
    : job.state === "waiting" && job.next_pass_at ? ` · ${fmtShortTime(job.next_pass_at)}`
      : ["running", "paused"].includes(job.state) && job.progress?.total ? ` · ${sweepPercent(job.progress)}%` : "";
  return `<span class="${meta.cls ? `badge ${meta.cls}` : "badge"}">${esc(meta.label + extra)}</span>`;
}

function sweepProviderCell(source) {
  if (!sweepAvailable(source)) return `<span class="muted small">${esc(sweepUnavailableReason(source))}</span>`;
  const provider = source.provider_state || {};
  const marks = [];
  // Спільна пауза джерела (після збою звичайної перевірки) і власна пауза обходу (після збоїв його запитів).
  if (provider.paused) marks.push(`<span class="badge badge--danger">Спільна пауза до ${esc(fmtShortTime(provider.resume_at))}</span>`);
  if (secondsUntil(provider.backoff_until)) marks.push(`<span class="badge badge--warn">Пауза обходу до ${esc(fmtShortTime(provider.backoff_until))}</span>`);
  if (provider.slowdown > 1) marks.push(`<span class="badge badge--warn">Сповільнено ×${esc(fmtCount(provider.slowdown))}</span>`);
  if (provider.using_proxy) marks.push('<span class="badge badge--accent">Через проксі</span>');
  return marks.join(" ") || '<span class="badge badge--ok">Без обмежень</span>';
}

/* «Усі джерела»: обидва завдання кожного джерела й кнопка перемикання джерела в шапці. */
function sweepSourcesHTML(data) {
  const sources = data?.sources || [];
  if (!sources.length) return '<tbody><tr><td class="muted">Джерел для обходу немає.</td></tr></tbody>';
  return `<thead><tr><th>Джерело</th><th>Довідник</th><th>${esc(SWEEP_MODE_LABEL.all)}</th><th>${esc(SWEEP_MODE_LABEL.missing)}</th>`
    + '<th>Постачальник</th><th><span class="visually-hidden">Дія</span></th></tr></thead><tbody>'
    + sources.map((source) => {
      const current = source.source_id === state.source;
      const catalog = source.catalog;
      // Позначка «вибрано» має той самий data-sweep-source, що й «Відкрити», яку вона змінює: на неї
      // переходить фокус клавіатури після перемикання джерела (paintSweepBlock), а не падає на body.
      return `<tr${current ? ' class="is-current"' : ""}>
      <td><strong>${esc(source.name || source.source_id)}</strong><div class="muted small">${esc(source.source_id)}</div></td>
      <td class="nowrap">${catalog ? `${esc(fmtCount(catalog.streets_total))} вулиць<div class="muted small">без даних ${esc(fmtCount(catalog.streets_without_data))}</div>`
        : '<span class="muted">—</span>'}</td>
      <td>${sweepJobBadge(source, source.jobs?.all)}</td>
      <td>${sweepJobBadge(source, source.jobs?.missing)}</td>
      <td>${sweepProviderCell(source)}</td>
      <td class="nowrap">${current ? `<span class="muted small" tabindex="-1" data-sweep-source="${esc(source.source_id)}">вибрано</span>`
        : `<button class="btn btn--sm" type="button" data-sweep-source="${esc(source.source_id)}">Відкрити</button>`}</td>
    </tr>`;
    }).join("") + "</tbody>";
}

function setSweepHint(mode, text, isError = false) {
  const hint = $(SWEEP_IDS[mode].hint);
  hint.textContent = text;
  hint.className = isError ? "address-form__hint is-error" : "address-form__hint";
}

/* Поле, в якому зараз курсор, оновлення стану не чіпає. */
function sweepFocused(element) {
  return !!element && typeof document.activeElement !== "undefined" && document.activeElement === element;
}

function sweepInputValues(mode) {
  const ids = SWEEP_IDS[mode];
  return {
    delay: String($(ids.delay).value ?? "").trim(),
    period: String($(ids.period).value ?? "").trim(),
    proxy: !!$(ids.proxy).checked,
  };
}

/* Поки прохід триває, блок стану завдання змінюється на кожному оновленні (відлік, прогрес).
   Незмінений список «Останні помилки» лишається тим самим елементом — замінюється лише розмітка
   навколо нього: відкритий список не згортається, фокус клавіатури лишається на «Останні помилки»,
   а зчитувач екрана не губить місця в списку. Якщо змінився сам список, блок перемальовується
   повністю: відкритий список лишається відкритим, а фокус переходить на нове «Останні помилки»
   без прокручування сторінки. */
function paintSweepStatus(mode, box, { before, errors, after }) {
  const key = `${mode}Errors`;
  const list = errors && errors === state.sweepPainted[key] ? box.querySelector?.("details[data-key]") : null;
  if (list?.parentNode === box && typeof list.insertAdjacentHTML === "function") {
    for (const node of [...box.childNodes]) if (node !== list) node.remove();
    list.insertAdjacentHTML("beforebegin", before);
    list.insertAdjacentHTML("afterend", after);
  } else {
    const open = !!box.querySelector?.("details[open]");
    const focused = document.activeElement;
    const refocus = !!focused && !!box.contains?.(focused);
    box.innerHTML = before + errors + after;
    if (open) box.querySelector?.("details")?.setAttribute("open", "");
    if (refocus) box.querySelector?.("summary")?.focus({ preventScroll: true });
  }
  state.sweepPainted[key] = errors;
}

function renderSweepJob(mode, source) {
  const ids = SWEEP_IDS[mode];
  const job = source?.jobs?.[mode] || null;
  const available = sweepAvailable(source) && !!job;
  const meta = sweepStateMeta(source, job);
  $(ids.state).className = meta.cls ? `badge ${meta.cls}` : "badge";
  $(ids.state).textContent = meta.label;
  $(ids.phase).textContent = available ? sweepPhaseText(job) : "";
  const parts = job ? sweepJobStatusParts(job, source, mode) : { before: "", errors: "", after: "" };
  const html = parts.before + parts.errors + parts.after;
  // Перемальовуємо лише змінене: інакше відкритий список помилок згортався б щоразу.
  if (html !== state.sweepPainted[mode]) {
    paintSweepStatus(mode, $(ids.status), parts);
    state.sweepPainted[mode] = html;
  }
  const limits = sweepLimits();
  const [minHours, maxHours] = sweepPeriodRange(mode, limits);
  const delay = $(ids.delay), period = $(ids.period), proxy = $(ids.proxy);
  delay.min = String(limits.min_delay_seconds);
  delay.max = String(limits.max_delay_seconds);
  period.min = String(minHours);
  period.max = String(maxHours);
  // Значення, яке оператор змінив і ще не застосував, оновлення стану не перезаписує.
  if (job?.settings && !state.sweepDirty[mode]) {
    if (!sweepFocused(delay)) delay.value = String(job.settings.delay_seconds);
    if (!sweepFocused(period)) period.value = String(sweepHours(job.settings.period_seconds));
    if (!sweepFocused(proxy)) proxy.checked = !!job.settings.use_proxy;
  }
  const busy = state.sweepBusy;
  const mine = busy?.mode === mode ? busy.action : null;
  const [action, label] = sweepPrimary(job);
  $(ids.start).textContent = mine && mine !== "pause" && mine !== "save" ? SWEEP_BUSY_LABEL[mine] : label;
  $(ids.start).disabled = !!busy || !available || !action;
  const group = source?.group_sweep;
  const groupActive = group?.enabled && ["running", "waiting"].includes(group.state) && group.modes?.includes(mode);
  $(ids.pause).textContent = mine === "pause" ? SWEEP_BUSY_LABEL.pause : "Призупинити";
  $(ids.pause).disabled = !!busy || !available || (!groupActive && !["running", "waiting"].includes(job?.state));
  $(ids.save).textContent = mine === "save" ? SWEEP_BUSY_LABEL.save : "Застосувати параметри";
  $(ids.save).disabled = !!busy || !available || !state.sweepDirty[mode];
  for (const field of [delay, period, proxy]) field.disabled = !available;
}

/* Блок вкладки перемальовується лише зі зміною розмітки: оновлення кожні 5 с інакше щоразу
   забирало б фокус клавіатури з кнопки «Відкрити». Якщо таблицю все ж перемальовано,
   фокус переходить на елемент того самого джерела: «Відкрити» або, якщо джерело щойно
   вибрали цією кнопкою, позначку «вибрано» в її рядку. Сторінка при цьому не прокручується. */
function paintSweepBlock(key, selector, html) {
  if (html === state.sweepPainted[key]) return;
  const box = $(selector);
  const focused = document.activeElement;
  const sourceId = focused && box.contains?.(focused) ? focused.dataset?.sweepSource : null;
  box.innerHTML = html;
  state.sweepPainted[key] = html;
  if (sourceId) {
    [...(box.querySelectorAll?.("[data-sweep-source]") || [])].find((item) => item.dataset.sweepSource === sourceId)
      ?.focus({ preventScroll: true });
  }
}

function renderSweep() {
  const source = sweepSourceStatus();
  paintSweepBlock("sources", "#sweepSources", state.sweep ? sweepSourcesHTML(state.sweep) : "");
  const reason = state.sweepError ? `Не вдалося завантажити стан обходу: ${state.sweepError}`
    : !state.sweep ? ""
      : !source ? "Це джерело не налаштоване для обходу вулиць."
        : sweepAvailable(source) ? "" : sweepUnavailableReason(source);
  $("#sweepUnavailable").hidden = !reason;
  $("#sweepUnavailable").textContent = reason;
  paintSweepBlock("summary", "#sweepSummary", sweepCatalogHTML(source));
  paintSweepBlock("provider", "#sweepProvider", sweepProviderHTML(source));
  renderSweepGroupControls(source);
  for (const mode of SWEEP_MODES) renderSweepJob(mode, source);
}

function sweepGroupValues() {
  return { enabled: !!$("#sweepGroupEnabled").checked, delay: String($("#sweepGroupDelay").value ?? "").trim() };
}

function setSweepGroupHint(message, error = false) {
  const hint = $("#sweepGroupHint");
  hint.textContent = message;
  hint.className = `address-form__hint${error ? " is-error" : ""}`;
}

function renderSweepGroupControls(source) {
  const group = source?.source_id === "dtek-kyiv" ? source.group_sweep : null;
  const settings = group?.settings;
  $("#sweepGroupControls").hidden = !settings;
  const enabled = $("#sweepGroupEnabled"), delay = $("#sweepGroupDelay"), save = $("#sweepGroupSave");
  if (settings && !state.sweepGroupDirty) {
    if (!sweepFocused(enabled)) enabled.checked = !!settings.enabled;
    if (!sweepFocused(delay)) delay.value = String(settings.delay_seconds);
  }
  const available = !!settings && sweepAvailable(source);
  enabled.disabled = delay.disabled = !available || !!state.sweepBusy;
  save.disabled = !available || !!state.sweepBusy || !state.sweepGroupDirty;
  save.textContent = state.sweepBusy?.mode === "group" ? "Збереження…" : "Зберегти параметри YASNO";
}

function markSweepGroupDirty() {
  const settings = sweepSourceStatus()?.group_sweep?.settings;
  const input = sweepGroupValues();
  state.sweepGroupDirty = !!settings && (input.enabled !== !!settings.enabled
    || !input.delay || Number(input.delay) !== Number(settings.delay_seconds));
  setSweepGroupHint("");
  renderSweepGroupControls(sweepSourceStatus());
}

async function saveSweepGroup() {
  const source = sweepSourceStatus();
  if (state.sweepBusy || state.source !== "dtek-kyiv" || !source?.group_sweep?.settings || !sweepAvailable(source)) return;
  const sent = sweepGroupValues();
  const delay = Number(sent.delay);
  if (!sent.delay || !Number.isFinite(delay) || delay < 1 || delay > 600) {
    setSweepGroupHint("Пауза між запитами YASNO — від 1 до 600 с.", true);
    return;
  }
  if (!state.sweepGroupDirty) return;
  const controller = state.controller;
  const sourceId = state.source;
  state.sweepBusy = { mode: "group", action: "save" };
  setSweepGroupHint("");
  renderSweep();
  let resync = false;
  try {
    const data = await getJSON(`/api/admin/street-sweep/${encodeURIComponent(sourceId)}/group-sweep`, null, {
      method: "PATCH", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ enabled: sent.enabled, delay_seconds: delay }),
    });
    if (controller !== state.controller || sourceId !== state.source) return;
    state.sweepRequest += 1;
    state.sweepError = null;
    const current = sweepGroupValues();
    if (current.enabled === sent.enabled && current.delay === sent.delay) state.sweepGroupDirty = false;
    applySweepSource(data);
    setSweepGroupHint("Параметри YASNO збережено.");
  } catch (err) {
    if (err.name === "AbortError" || controller !== state.controller || sourceId !== state.source) return;
    setSweepGroupHint(`Не вдалося зберегти параметри YASNO: ${fetchErrorText(err)}`, true);
    resync = true;
  } finally {
    if (controller === state.controller && sourceId === state.source) {
      state.sweepBusy = null;
      renderSweep();
      if (resync) loadSweep({ silent: true });
      else scheduleSweepRefresh();
    }
  }
}

/* Часте оновлення потрібне, лише поки завдання вибраного джерела щось робить або чекає. */
function sweepNeedsRefresh(source) {
  // Недоступний обхід стоїть: його збережений стан не змінюється.
  if (!sweepAvailable(source)) return false;
  // Одноразовий обхід ДТЕК може закінчитися раніше за незалежну перевірку YASNO.
  const group = source?.source_id === "dtek-kyiv" ? source.group_sweep : null;
  if (group?.enabled && ["running", "waiting"].includes(group.state)) return true;
  if (source?.catalog_collection?.running) return true;
  return SWEEP_MODES.some((mode) => {
    const job = source?.jobs?.[mode];
    return job?.state === "running" || job?.state === "waiting"
      || (job?.state === "paused" && (job.paused_reason === "provider_failures" || !!job.current));
  });
}

/* Поки вкладка відкрита й видима, а завдання активні, стан оновлюється кожні 5 с:
   ланцюжок setTimeout, тож наступний запит іде лише після відповіді на попередній.
   Інакше вистачає звичайного tick() раз на 30 с. */
function scheduleSweepRefresh() {
  clearTimeout(state.sweepTimer);
  state.sweepTimer = null;
  if (activeTab() !== "sweep" || !sweepNeedsRefresh(sweepSourceStatus())) return;
  state.sweepTimer = setTimeout(() => {
    state.sweepTimer = null;
    if (activeTab() === "sweep" && document.visibilityState !== "hidden") loadSweep({ silent: true });
  }, SWEEP_REFRESH_MS);
}

async function loadSweep({ silent = false } = {}) {
  const request = ++state.sweepRequest;
  const controller = state.controller;
  clearTimeout(state.sweepTimer);
  state.sweepTimer = null;
  try {
    const data = await getJSON("/api/admin/street-sweep");
    // Старіша відповідь, відповідь під час дії чи для попереднього джерела не перемальовує новіший стан.
    if (request !== state.sweepRequest || controller !== state.controller || state.sweepBusy) return;
    state.sweep = data;
    state.sweepError = null;
    renderSweep();
  } catch (err) {
    if (err.name === "AbortError" || request !== state.sweepRequest || controller !== state.controller) return;
    state.sweepError = fetchErrorText(err);
    if (!silent) toast(`Не вдалося завантажити стан обходу: ${state.sweepError}`, true);
    renderSweep();
  } finally {
    if (request === state.sweepRequest && controller === state.controller && !state.sweepBusy) scheduleSweepRefresh();
  }
}

function readSweepSettings(mode) {
  const limits = sweepLimits();
  const [minHours, maxHours] = sweepPeriodRange(mode, limits);
  const input = sweepInputValues(mode);
  const delay = Number(input.delay);
  const hours = Number(input.period);
  if (!input.delay || !Number.isFinite(delay) || delay < limits.min_delay_seconds || delay > limits.max_delay_seconds) {
    setSweepHint(mode, `Пауза між запитами — від ${fmtCount(limits.min_delay_seconds)} до ${fmtCount(limits.max_delay_seconds)} с.`, true);
    return null;
  }
  if (!input.period || !Number.isFinite(hours) || hours < minHours || hours > maxHours) {
    const range = `від ${fmtCount(minHours)} до ${fmtCount(maxHours)} год`;
    setSweepHint(mode, mode === "missing" ? `Повторний пошук — ${range}${minHours === 0 ? " (0 — лише один прохід)" : ""}.`
      : `Період повторної перевірки — ${range}.`, true);
    return null;
  }
  setSweepHint(mode, "");
  return { delay_seconds: delay, period_seconds: Math.round(hours * 3600), use_proxy: input.proxy };
}

/* Поля форми відрізняються від налаштувань завдання на сервері. */
function sweepSettingsChanged(mode) {
  const settings = sweepSourceStatus()?.jobs?.[mode]?.settings;
  const input = sweepInputValues(mode);
  return !settings || !input.delay || !input.period
    || Number(input.delay) !== Number(settings.delay_seconds)
    || Math.round(Number(input.period) * 3600) !== Number(settings.period_seconds)
    || input.proxy !== !!settings.use_proxy;
}

/* Поле вважається зміненим, поки його значення відрізняється від налаштувань завдання. */
function markSweepDirty(mode) {
  state.sweepDirty[mode] = sweepSettingsChanged(mode);
  setSweepHint(mode, "");
  renderSweepJob(mode, sweepSourceStatus());
}

/* Надсилання форми — кнопка «Застосувати параметри» або Enter у полі — лише застосовує
   змінені параметри. Запуск, новий прохід і відновлення — тільки кнопкою дії: інакше
   новий період, введений з Enter, почав би прохід чи відновив би призупинений обхід. */
function submitSweepSettings(mode) {
  if (sweepSettingsChanged(mode)) return sweepAction(mode, "save");
  // Поля вже збігаються з сервером: нічого не надсилаємо, лише гасимо «Застосувати параметри».
  if (state.sweepDirty[mode]) markSweepDirty(mode);
}

function applySweepSource(item) {
  if (!item?.source_id) return;
  const sources = state.sweep?.sources || [];
  const known = sources.some((source) => source.source_id === item.source_id);
  state.sweep = { ...(state.sweep || {}), sources: known
    ? sources.map((source) => (source.source_id === item.source_id ? item : source)) : [...sources, item] };
  renderSweep();
}

function sweepPrimaryAction(mode) {
  return sweepPrimary(sweepSourceStatus()?.jobs?.[mode])[0];
}

/* start | restart | resume | pause | save. Дія повертає новий стан джерела одразу:
   сервіс лише змінює завдання, а запити до постачальника робить фонове завдання. */
async function sweepAction(mode, action) {
  if (!action || state.sweepBusy || !SWEEP_IDS[mode] || !state.source) return;
  const source = sweepSourceStatus();
  if (!source?.jobs?.[mode] || !sweepAvailable(source)) return;
  const settings = action === "pause" ? null : readSweepSettings(mode);
  if (action !== "pause" && !settings) return;
  const sent = sweepInputValues(mode);
  const sourceId = state.source;
  const controller = state.controller;
  const base = `/api/admin/street-sweep/${encodeURIComponent(sourceId)}/${mode}`;
  const options = { method: action === "save" ? "PATCH" : "POST" };
  if (settings) {
    options.headers = { "Content-Type": "application/json" };
    options.body = JSON.stringify(action === "restart" ? { ...settings, restart: true } : settings);
  }
  // Поки дія триває, відповіді на запити стану не малюються (loadSweep).
  state.sweepBusy = { mode, action };
  renderSweep();
  let resync = false;
  try {
    const data = await getJSON(action === "save" ? base : `${base}/${action === "restart" ? "start" : action}`, null, options);
    if (controller !== state.controller) return;
    // Стан, запитаний до дії чи під час неї, старший за її результат: сервіс міг відповісти на нього раніше.
    state.sweepRequest += 1;
    state.sweepError = null;
    applySweepSource(data);
    // Поле, змінене вже під час запиту, лишається зміненим.
    const current = sweepInputValues(mode);
    if (settings && Object.entries(sent).every(([key, value]) => current[key] === value)) state.sweepDirty[mode] = false;
    setSweepHint(mode, "");
    toast(SWEEP_DONE[action]);
  } catch (err) {
    if (err.name === "AbortError" || controller !== state.controller) return;
    const message = `Не вдалося ${SWEEP_FAILED[action]}: ${fetchErrorText(err)}`;
    setSweepHint(mode, message, true);
    toast(message, true);
    // Сервіс відмовив — стан на сторінці міг застаріти (джерело вимкнули, завдання змінили).
    resync = true;
  } finally {
    if (controller === state.controller) {
      state.sweepBusy = null;
      renderSweep();
      if (resync) loadSweep({ silent: true });
      else scheduleSweepRefresh();
    }
  }
}

/* Зміна джерела. Огляд спільний для всіх джерел, тож нове джерело показуємо одразу
   з уже отриманого стану, а tick() потім його оновить. */
function resetSweep() {
  state.sweepRequest += 1;
  state.sweepBusy = null;
  state.sweepDirty = { all: false, missing: false };
  state.sweepGroupDirty = false;
  setSweepGroupHint("");
  // На сторінці ще стан попереднього джерела: наступний рендер перемальовує картки й блоки, навіть порожніми.
  state.sweepPainted = { all: null, missing: null, allErrors: null, missingErrors: null, sources: null, summary: null, provider: null };
  clearTimeout(state.sweepTimer);
  state.sweepTimer = null;
  for (const mode of SWEEP_MODES) setSweepHint(mode, "");
  renderSweep();
}

function openSweepSource(event) {
  const id = event.target.closest?.("[data-sweep-source]")?.dataset.sweepSource;
  if (!id || id === state.source || !state.sources.some((item) => item.id === id)) return;
  $("#sourceSelect").value = id;
  return changeSource();
}

function initSweepControls() {
  $("#sweepReload").addEventListener("click", () => loadSweep());
  $("#sweepSources").addEventListener("click", openSweepSource);
  $("#sweepSummary").addEventListener("click", refreshSweepCatalog);
  $("#sweepGroupForm").addEventListener("submit", (event) => { event.preventDefault(); return saveSweepGroup(); });
  $("#sweepGroupEnabled").addEventListener("change", markSweepGroupDirty);
  $("#sweepGroupDelay").addEventListener("input", markSweepGroupDirty);
  for (const mode of SWEEP_MODES) {
    const ids = SWEEP_IDS[mode];
    // «Застосувати параметри» — єдина кнопка submit форми, тож її натискання й Enter у полі
    // приходять сюди однаково.
    $(ids.form).addEventListener("submit", (event) => {
      event.preventDefault();
      return submitSweepSettings(mode);
    });
    $(ids.start).addEventListener("click", () => sweepAction(mode, sweepPrimaryAction(mode)));
    $(ids.pause).addEventListener("click", () => sweepAction(mode, "pause"));
    $(ids.delay).addEventListener("input", () => markSweepDirty(mode));
    $(ids.period).addEventListener("input", () => markSweepDirty(mode));
    $(ids.proxy).addEventListener("change", () => markSweepDirty(mode));
  }
}

/* ---------- опитування ---------- */

async function forcePoll() {
  const btn = $("#refresh");
  const controller = state.controller;
  btn.disabled = true;
  btn.textContent = "Опитування…";
  try {
    const data = await getJSON("/poll", null, { method: "POST" });
    if (controller !== state.controller) return;
    toast(data.changed
      ? `Знімок #${data.snapshot_id}: змін — ${data.changes_count}`
      : `Знімок #${data.snapshot_id}: без змін`);
    // Послідовно: інакше tick побачить новий знімок раніше за reloadAll
    // і запустить ще одне фонове оновлення.
    await reloadAll();
    await tick();
  } catch (err) {
    if (err.name === "AbortError" || controller !== state.controller) return;
    toast(`Не вдалося виконати опитування: ${err.message}`, true);
  } finally {
    if (controller === state.controller) updateSourceControls();
  }
}

/* auto — фонове оновлення після нового знімка: адреси й вулиці не чіпаємо,
   щоб не скидати пошук і відкриту адресу. */
async function reloadAll({ auto = false } = {}) {
  state.weekCache.clear();
  state.todayCache = null;
  state.rawSnapshots = [];
  state.rawSnapshot = null;
  $("#rawSnap").innerHTML = "";
  // Адреси працюють і до отримання першого загального знімка.
  const addresses = auto ? null : loadAddresses();
  try {
    state.snapshot = await getJSON("/api/v1/snapshot");
    renderQueueState();
    await loadGroups();
    await Promise.all([loadToday(), loadWeek(), loadChanges(), ...(auto ? [] : [loadStreets()])]);
    if (activeTab() === "raw") await loadRaw();
    if (activeTab() === "logs") await loadProviderLogs({ silent: true });
  } catch (err) {
    if (err.name === "AbortError") return;
    $("#todayEmpty").hidden = false;
    $("#todayEmpty").textContent = `Дані джерела поки недоступні: ${err.message}`;
    if (!auto) toast(`Не вдалося завантажити дані: ${err.message}`, true);
  }
  await addresses;
}

/* ---------- старт ---------- */

/* Вихід (adminLogout із common.js): сервер відкликає сесію, далі — публічна
   сторінка. Якщо вийти не вдалося, лишаємося тут і кажемо про це тостом. */
function logoutAdmin() {
  return adminLogout((message) => toast(message, true));
}

function initControls() {
  $("#adminLogout").addEventListener("click", logoutAdmin);
  $("#sourceSelect").addEventListener("change", changeSource);
  $("#todayGroup").addEventListener("change", () => {
    storeValue(`power_group:${state.source}`, $("#todayGroup").value);
    loadToday();
  });
  $("#weekGroup").addEventListener("change", loadWeek);
  $("#weekDay").addEventListener("change", loadWeek);
  $("#refresh").addEventListener("click", forcePoll);
  initAddressControls();

  $("#streetSearch").addEventListener("input", debounce(() => loadStreets(), 300));
  $("#streetsMore").addEventListener("click", () => loadStreets(true));

  for (const id of ["#chSection", "#chHours"]) $(id).addEventListener("change", loadChanges);
  $("#chGroup").addEventListener("input", debounce(loadChanges, 300));

  $("#rawSnap").addEventListener("change", loadRaw);
  $("#rawTabs").addEventListener("click", (e) => {
    const btn = e.target.closest(".tab");
    if (!btn) return;
    $$("#rawTabs .tab").forEach((b) => b.classList.toggle("is-active", b === btn));
    state.rawTab = btn.dataset.raw;
    renderRaw();
  });

  $("#proxyForm").addEventListener("submit", saveProxy);
  $("#proxyCheckBtn").addEventListener("click", checkProxyHealth);
  $("#proxyHubForm")?.addEventListener("submit", saveProxyHub);
  $("#proxyHubCheckBtn")?.addEventListener("click", checkProxyHubHealth);
  $("#proxyPoolScanBtn").addEventListener("click", scanProxyPool);
  $("#proxyPoolAddForm").addEventListener("submit", addProxyPoolCandidate);
  $("#proxyPoolImportForm").addEventListener("submit", importProxyPool);
  $("#proxyPoolTable").addEventListener("click", proxyPoolAction);
  $("#mobileAdd")?.addEventListener("click", () => editMobile("allow"));
  $("#mobileDevices")?.addEventListener("click", event => {
    const btn = event.target.closest("[data-phone-action]");
    if (!btn) return;
    const device = mobileRows.find(d => d.id === btn.closest("[data-phone]").dataset.phone);
    if (device) editMobile(btn.dataset.phoneAction, device);
  });
  $("#mobileForm")?.addEventListener("submit", saveMobile);
  $("#mobileDialog")?.addEventListener("cancel", event => {
    if ($("#mobileConfirm").disabled) event.preventDefault();
  });
  $("#mobileCancel")?.addEventListener("click", () => $("#mobileDialog").close());
  $("#workersReloadBtn")?.addEventListener("click", () => loadWorkers());
  $("#workersList")?.addEventListener("click", workerListAction);
  $("#workersList")?.addEventListener("submit", workerLimitsSubmit);

  for (const { wrap, menu, summary } of LOG_FILTER_COMBOS) {
    $(menu)?.addEventListener("change", () => {
      updateMultiComboSummary(menu, summary);
      loadProviderLogs();
    });
    $(wrap)?.addEventListener("toggle", () => {
      if (!$(wrap).open) return;
      for (const other of LOG_FILTER_COMBOS) {
        if (other.wrap !== wrap && $(other.wrap)) $(other.wrap).open = false;
      }
    });
    updateMultiComboSummary(menu, summary);
  }
  document.addEventListener("click", (e) => {
    const actionBtn = e.target?.closest?.(".multi-combo__action");
    if (actionBtn) {
      e.preventDefault();
      const wrap = actionBtn.closest(".multi-combo");
      if (!wrap) return;
      const isAll = actionBtn.dataset.action === "all";
      const inputs = wrap.querySelectorAll('input[type="checkbox"]');
      for (const input of inputs) input.checked = isAll;
      const combo = LOG_FILTER_COMBOS.find((c) => $(c.wrap) === wrap);
      if (combo) {
        updateMultiComboSummary(combo.menu, combo.summary);
        loadProviderLogs();
      }
      return;
    }
    if (e.target?.closest?.(".multi-combo")) return;
    for (const { wrap } of LOG_FILTER_COMBOS) {
      if ($(wrap)) $(wrap).open = false;
    }
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      for (const { wrap } of LOG_FILTER_COMBOS) {
        const el = $(wrap);
        if (el && el.open) {
          el.open = false;
          el.querySelector("summary")?.focus?.();
        }
      }
    }
  });
  $("#logsResetFiltersBtn").addEventListener("click", resetProviderLogFilters);
  $("#logsRefreshBtn").addEventListener("click", () => loadProviderLogs());
  $("#logsClearBtn").addEventListener("click", clearProviderLogs);
  initSweepControls();

  for (const selector of ["#addressSettlement", "#addressStreet", "#addressBuilding", "#chGroup"]) enhanceCombobox($(selector));
  initThemeToggle($("#themeToggle"));
}

async function boot() {
  initTabs();
  initControls();
  $("#liveDot").className = "brand__dot is-load";
  try {
    await loadSources();
  } catch (err) {
    // Сесія завершилася — сторінка вже йде на форму входу.
    if (err.name === "AbortError") return;
    $("#liveDot").className = "brand__dot is-err";
    $("#brandSub").textContent = `сервіс недоступний: ${err.message}`;
    toast(`Не вдалося завантажити джерела: ${err.message}`, true);
    return;
  }
  await tick();
  await reloadAll();
  // Фоновий стан раз на 30 с; прихована вкладка не опитує сервіс.
  setInterval(() => { if (document.visibilityState !== "hidden") tick(); }, 30000);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") {
      tick();
      if (activeTab() === "workers") loadWorkers({ silent: true });
    }
  });
}

document.addEventListener("DOMContentLoaded", boot);
