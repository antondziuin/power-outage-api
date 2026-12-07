/* Клієнтська сторінка: вибір будинку та готові посилання на його API.
   Спільні функції (екранування, графік, пошукові списки) — у common.js. */
"use strict";

const clientState = {
  source: null, sources: [], controller: new AbortController(), required: false,
  optionalStreet: false, supported: false, streets: [], streetRequest: 0,
  buildingRequest: 0, buildingsKey: null, generation: 0, submitRequest: 0, submitting: false,
  saved: [], savedRequest: 0, pendingBuilding: null, prefill: null,
};
const clientBase = (() => {
  if (location.protocol !== "file:") return location.origin;
  let saved;
  try { saved = localStorage.getItem("dtek_api"); } catch { /* Сховище недоступне. */ }
  return (new URLSearchParams(location.search).get("api") || saved || "http://127.0.0.1:8000").replace(/\/$/, "");
})();
const client$ = (id) => document.getElementById(id);

const CLIENT_ENDPOINTS = [
  { key: "state", label: "Стан і графіки", primary: true,
    about: "Чи повідомляє постачальник про відключення, лінії живлення будинку, їхні черги та графіки. Найзручніше для автоматизацій." },
  { key: "", label: "Повна інформація", about: "Підписка, останній стан і сира відповідь постачальника одним запитом." },
  { key: "raw", label: "Сира відповідь постачальника", about: "Оригінальний JSON постачальника й окремо дані саме цього будинку." },
  { key: "history", label: "Історія змін", about: "Події українською: зміна черги чи графіка, початок і завершення відключень." },
  { key: "snapshots", label: "Історичні знімки", about: "Усі збережені стани адреси разом із сирими даними." },
];

/* Доступ до посилання: дані адреси — лише з авторизацією, графіки черг — публічні. */
const CLIENT_ACCESS = {
  private: {
    label: "лише з авторизацією", tone: "",
    about: "У браузері — після входу в адмінку, в автоматизаціях — із заголовком Authorization: Bearer <токен>",
    icon: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="5" y="10.5" width="14" height="10" rx="2.2" fill="none" stroke="currentColor" stroke-width="2.2"/><path d="M8.5 10.5V7.8a3.5 3.5 0 0 1 7 0v2.7" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/></svg>',
  },
  public: { label: "публічні, без пароля", tone: " badge--ok", about: "Відкриваються без входу й заголовка Authorization", icon: "" },
};

function clientProviderURL(value) {
  return safeHttpURL(value);
}

function clientURL(path, params = {}) {
  const url = new URL(path, clientBase);
  for (const [key, value] of Object.entries({ ...params, source: clientState.source })) {
    if (value != null) url.searchParams.set(key, value);
  }
  return url.href;
}

async function clientJSON(path, params, options = {}) {
  const controller = clientState.controller;
  try {
    const response = await fetch(clientURL(path, params), {
      ...options, signal: controller.signal, headers: { Accept: "application/json", ...options.headers },
    });
    // Сесія адмінки завершилася: сторінка переходить на форму входу, тож викликачі мовчать.
    // Відкрита з диска сторінка не перенаправляється — там лишається звичайна помилка нижче.
    if (isAdminAuthError(response) && redirectToAdminLogin()) {
      const login = new Error("Потрібен вхід адміністратора"); login.name = "AbortError"; throw login;
    }
    let data = null;
    try { data = await response.json(); } catch { /* Відповідь не JSON. */ }
    if (!response.ok) {
      throw new Error(typeof data?.detail === "string" ? data.detail
        : data?.detail ? "Перевірте правильність адреси та повторіть спробу" : `HTTP ${response.status}`);
    }
    if (data == null) throw new Error("Сервіс повернув некоректну відповідь");
    if (controller !== clientState.controller) throw new Error("Джерело змінилося");
    return data;
  } catch (error) {
    if (controller !== clientState.controller) {
      const aborted = new Error("Джерело змінилося"); aborted.name = "AbortError"; throw aborted;
    }
    throw error;
  }
}

function clientNotice(text, error = false) {
  client$("clientLookupStatus").textContent = text;
  client$("clientLookupStatus").classList.toggle("is-error", error);
}

function clientClearResult() {
  clientState.generation += 1;
  client$("clientResult").hidden = true;
  client$("clientResult").innerHTML = "";
  client$("clientCopyStatus").textContent = "";
}

function clientUpdateSubmit() {
  const validStreet = !!client$("clientStreet").value.trim() || (clientState.optionalStreet && !!client$("clientSettlement").value);
  client$("clientSubmit").disabled = clientState.submitting || !clientState.supported || !validStreet || !client$("clientBuilding").value;
  client$("clientSubmit").textContent = clientState.submitting ? "Отримуємо посилання…" : "Отримати посилання";
}

function clientClearBuildings() {
  clientState.buildingRequest += 1;
  clientState.buildingsKey = null;
  client$("clientBuilding").innerHTML = '<option value="">Спочатку оберіть вулицю</option>';
  client$("clientBuilding").disabled = true;
  clientUpdateSubmit();
}

function clientSourceInfo() {
  return clientState.sources.find((item) => item.id === clientState.source) || null;
}

async function clientChangeSource() {
  clientState.controller.abort(); clientState.controller = new AbortController();
  clientState.source = client$("clientSource").value;
  clientState.supported = false; clientState.required = false; clientState.optionalStreet = false;
  clientState.streets = []; clientState.streetRequest += 1; clientState.submitRequest += 1; clientState.submitting = false;
  clientState.saved = []; clientState.pendingBuilding = null;
  try { localStorage.setItem("power_source", clientState.source); } catch { /* Сховище недоступне. */ }
  clientClearResult(); clientClearBuildings(); clientRenderSaved(); clientUpdateLinks();
  client$("clientSettlement").innerHTML = '<option value="">Оберіть населений пункт</option>';
  client$("clientSettlement").required = false;
  client$("clientSettlementField").hidden = true;
  client$("clientStreet").value = ""; client$("clientStreet").disabled = true;
  client$("clientStreet").required = true; client$("clientStreet").placeholder = "Почніть вводити назву вулиці…";
  client$("clientStreets").innerHTML = "";
  client$("clientForm").classList.remove("is-unsupported");
  clientNotice("Завантаження адресного довідника…");
  try {
    const data = await clientJSON("/api/v1/address/settlements");
    clientState.supported = data.supported !== false; clientState.required = !!data.required;
    if (!clientState.supported) {
      const url = clientProviderURL(clientSourceInfo()?.url);
      client$("clientForm").classList.add("is-unsupported");
      // Причину (CAPTCHA, лише PDF, немає довідника) називає сервіс.
      const reason = String(data.unsupported_reason || "він не публікує адресний довідник").trim().replace(/\.?$/, ".");
      client$("clientLookupStatus").innerHTML = `Адресні посилання для цього постачальника поки недоступні: ${esc(reason)}`
        + (url ? ` <a class="source-link" href="${esc(url)}" target="_blank" rel="noopener noreferrer">Знайти адресу на сайті постачальника ↗</a>` : "");
      return;
    }
    client$("clientSettlementField").hidden = !clientState.required;
    client$("clientSettlement").required = clientState.required;
    client$("clientSettlement").innerHTML = '<option value="">Оберіть населений пункт</option>'
      + (data.settlements || []).map((name) => `<option value="${esc(name)}">${esc(name)}</option>`).join("");
    client$("clientStreet").disabled = clientState.required;
    clientNotice(clientState.required ? "Почніть з населеного пункту." : "Оберіть вулицю та будинок.");
    clientLoadSaved();
    if (clientState.prefill) await clientApplyPrefill();
    else if (!clientState.required) await clientLoadStreets();
  } catch (error) {
    if (error.name !== "AbortError") clientNotice(`Не вдалося завантажити адреси: ${error.message}`, true);
  }
}

async function clientLoadStreets() {
  const request = ++clientState.streetRequest;
  const settlement = client$("clientSettlement").value;
  const q = client$("clientStreet").value.trim();
  if (!clientState.supported || (clientState.required && !settlement)) return;
  try {
    const data = await clientJSON("/api/v1/address/streets", { settlement, q });
    if (request !== clientState.streetRequest || settlement !== client$("clientSettlement").value || q !== client$("clientStreet").value.trim()) return;
    clientState.streets = data.streets || [];
    clientState.optionalStreet = !!data.street_optional && !!settlement;
    client$("clientStreet").disabled = clientState.optionalStreet;
    client$("clientStreet").required = !clientState.optionalStreet;
    client$("clientStreet").placeholder = clientState.optionalStreet ? "Без назви вулиці" : "Почніть вводити назву вулиці…";
    if (clientState.optionalStreet) client$("clientStreet").value = "";
    client$("clientStreets").innerHTML = clientState.streets.map((name) => `<option value="${esc(name)}"></option>`).join("");
    if (clientState.optionalStreet || (q && clientState.streets.includes(q))) await clientLoadBuildings();
    else clientNotice(q && !clientState.streets.length ? "Вулицю не знайдено. Перевірте назву або оберіть інший населений пункт." : "Оберіть вулицю зі списку.", q && !clientState.streets.length);
  } catch (error) {
    if (error.name !== "AbortError" && request === clientState.streetRequest) clientNotice(`Не вдалося отримати вулиці: ${error.message}`, true);
  }
}

async function clientLoadBuildings() {
  const settlement = client$("clientSettlement").value;
  const street = client$("clientStreet").value.trim();
  if (!street && !(clientState.optionalStreet && settlement)) return;
  const key = `${settlement}\n${street}`;
  if (key === clientState.buildingsKey) return;
  const request = ++clientState.buildingRequest; clientState.buildingsKey = key;
  client$("clientBuilding").disabled = true;
  client$("clientBuilding").innerHTML = '<option value="">Завантаження будинків…</option>';
  clientUpdateSubmit(); clientNotice("Отримуємо будинки від постачальника. Це може тривати кілька секунд…");
  try {
    const data = await clientJSON("/api/v1/address/buildings", { settlement, street });
    if (request !== clientState.buildingRequest || key !== `${client$("clientSettlement").value}\n${client$("clientStreet").value.trim()}`) return;
    const buildings = sortBuildings(data.buildings || []);
    const unconfirmed = new Set(data.unconfirmed_buildings || []);
    client$("clientBuilding").innerHTML = '<option value="">Оберіть будинок</option>'
      + buildings.map((number) => `<option value="${esc(number)}">${esc(buildingLabel(number))}${unconfirmed.has(number) ? " (резервний довідник)" : ""}</option>`).join("");
    client$("clientBuilding").disabled = !buildings.length;
    const pending = clientState.pendingBuilding;
    clientState.pendingBuilding = null;
    if (pending != null && buildings.includes(pending)) client$("clientBuilding").value = pending;
    clientNotice(!buildings.length ? "Постачальник не повернув будинків для цієї вулиці."
      : client$("clientBuilding").value ? "Натисніть «Отримати посилання»." : `Знайдено будинків: ${buildings.length}. Оберіть свій.`, !buildings.length);
    clientUpdateSubmit();
    // Щойно обрали вулицю — одразу відкриваємо список будинків.
    if (buildings.length && !client$("clientBuilding").value && document.activeElement && document.activeElement === client$("clientStreet")) {
      client$("clientBuilding")._combo?.focus();
    }
  } catch (error) {
    if (error.name === "AbortError" || request !== clientState.buildingRequest) return;
    clientState.buildingsKey = null;
    client$("clientBuilding").innerHTML = '<option value="">Не вдалося отримати будинки</option>';
    clientNotice(`Не вдалося отримати будинки: ${error.message}. Оберіть вулицю повторно.`, true);
  }
}

function clientAddress() {
  return { settlement: clientState.required ? client$("clientSettlement").value : "", street: client$("clientStreet").value.trim(), building: client$("clientBuilding").value };
}

function clientSubscriptionAddress(subscription) {
  return [subscription.settlement, subscription.street, buildingLabel(subscription.building)].filter(Boolean).join(", ");
}

/* ---------- збережені адреси ---------- */

async function clientLoadSaved() {
  const request = ++clientState.savedRequest;
  try {
    const data = await clientJSON("/api/v1/subscriptions");
    if (request !== clientState.savedRequest) return;
    clientState.saved = data.subscriptions || [];
    clientRenderSaved();
  } catch { /* Список лише для зручності; форма працює і без нього. */ }
}

function clientRememberSaved(subscription) {
  if (!subscription || subscription.archived) return;
  const index = clientState.saved.findIndex((item) => item.id === subscription.id);
  if (index >= 0) clientState.saved[index] = subscription;
  else clientState.saved.push(subscription);
  clientRenderSaved();
}

function clientRenderSaved() {
  const box = client$("clientSaved"), list = client$("clientSavedList");
  if (!box || !list) return;
  box.hidden = !clientState.saved.length;
  client$("clientLayout")?.classList.toggle("has-saved", clientState.saved.length > 0);
  list.innerHTML = clientState.saved.map((item) => {
    const checked = item.last_checked_at || item.last_checked;
    return `<li><button type="button" class="saved-item" data-saved="${esc(item.id)}">
      <span class="status-dot ${item.last_error ? "is-err" : item.enabled ? "is-ok" : ""}" aria-hidden="true"></span>
      <span class="saved-item__title">${esc(item.label || clientSubscriptionAddress(item))}</span>
      <span class="saved-item__meta">${item.label ? `${esc(clientSubscriptionAddress(item))} · ` : ""}${item.enabled ? "відстежується" : "на паузі"}${checked ? ` · перевірено ${esc(fmtAgo(checked))}` : ""}</span>
    </button></li>`;
  }).join("");
}

/* Показ збереженої адреси без пошуку: форма заповнюється для наочності. */
async function clientOpenSaved(id) {
  const subscription = clientState.saved.find((item) => item.id === id);
  if (!subscription) return;
  clientFillAddress(subscription);
  const generation = clientState.generation, controller = clientState.controller;
  clientNotice("Отримуємо дані обраної адреси…");
  try {
    const detail = await clientJSON(`/api/v1/subscriptions/${encodeURIComponent(id)}`);
    if (generation !== clientState.generation || controller !== clientState.controller) return;
    clientShowResult(detail);
  } catch (error) {
    if (error.name !== "AbortError") clientNotice(`Не вдалося отримати адресу: ${error.message}`, true);
  }
}

/* Заповнює поля адресою; будинки довантажуються у фоні. */
function clientFillAddress(address) {
  clientClearResult();
  clientClearBuildings();
  if (clientState.required) client$("clientSettlement").value = address.settlement || "";
  client$("clientStreet").disabled = false;
  client$("clientStreet").value = address.street || "";
  clientState.optionalStreet = !address.street && !!address.settlement;
  clientState.pendingBuilding = address.building;
  client$("clientBuilding").innerHTML = `<option value="">Оберіть будинок</option><option value="${esc(address.building)}">${esc(buildingLabel(address.building))}</option>`;
  client$("clientBuilding").value = address.building;
  client$("clientBuilding").disabled = false;
  clientUpdateSubmit();
  clientLoadStreets();
}

/* Адреса з посилання ?street=…&building=…: заповнюємо поля, а для вже
   збереженої адреси одразу показуємо посилання (без створення підписки). */
async function clientApplyPrefill() {
  const prefill = clientState.prefill;
  clientState.prefill = null;
  if (clientState.required && prefill.settlement && ![...client$("clientSettlement").options].some((option) => option.value === prefill.settlement)) {
    clientNotice("Населений пункт із посилання не знайдено в довіднику постачальника.", true);
    return;
  }
  clientFillAddress(prefill);
  await clientLoadSavedNow();
  const existing = clientState.saved.find((item) => item.settlement === (clientState.required ? prefill.settlement : "")
    && item.street === prefill.street && item.building === prefill.building);
  if (existing) await clientOpenSaved(existing.id);
  else clientNotice("Адресу заповнено з посилання. Натисніть «Отримати посилання».");
}

async function clientLoadSavedNow() {
  clientState.savedRequest += 1;
  await clientLoadSaved();
}

/* ---------- результат ---------- */

function clientUpdateLinks(address = null) {
  const back = client$("clientBack"), home = client$("clientHome");
  const params = new URLSearchParams();
  if (clientState.source) params.set("source", clientState.source);
  if (location.protocol === "file:") params.set("api", clientBase);
  // Сторінка — частина адмінки: повертаємося до її переглядача з тим самим джерелом.
  const main = `admin.html?${params}`;
  if (back) back.href = `${main}${address ? "#addresses" : ""}`;
  if (home) home.href = main;
  // Адреса сторінки зберігає вибір: її можна додати в закладки або надіслати.
  try {
    const page = new URL(location.href);
    for (const key of ["source", "settlement", "street", "building"]) page.searchParams.delete(key);
    if (clientState.source) page.searchParams.set("source", clientState.source);
    if (address) {
      if (address.settlement) page.searchParams.set("settlement", address.settlement);
      page.searchParams.set("street", address.street);
      page.searchParams.set("building", address.building);
    }
    history.replaceState(null, "", page);
  } catch { /* file:// або середовище без history */ }
}

function clientEndpoint(item, url, access = "private") {
  const mode = CLIENT_ACCESS[access];
  return `<li class="endpoint${item.primary ? " endpoint--primary" : ""}" data-endpoint="${esc(url)}" data-label="${esc(item.label)}" data-access="${esc(access)}">
    <div class="endpoint__text">
      <p class="endpoint__title"><span class="method">GET</span><strong>${esc(item.label)}</strong>${item.primary ? '<span class="badge badge--accent">рекомендовано</span>' : ""}<span class="badge endpoint__access${mode.tone}" title="${esc(mode.about)}">${mode.icon}${esc(mode.label)}</span></p>
      ${item.about ? `<p class="endpoint__about">${esc(item.about)}</p>` : ""}
      <code class="endpoint__url">${esc(url)}</code>
    </div>
    <div class="endpoint__actions">
      <button type="button" class="btn btn--sm" data-copy>Копіювати</button>
      <a class="btn btn--sm btn--ghost" href="${esc(url)}" target="_blank" rel="noopener noreferrer">Відкрити</a>
    </div>
  </li>`;
}

function clientScheduleAvailable(state) {
  const availability = state.schedule_status?.availability;
  return state.schedule_applicable !== false && (!availability || availability === "available")
    && !(state.lines || []).some((line) => line.schedule?.context_only === true);
}

function clientScheduleNote(state) {
  if (clientScheduleAvailable(state)) return "";
  const message = state.schedule_status?.message;
  return typeof message === "string" && message.trim() ? message.trim()
    : "Погодинний графік зараз не застосовується до цієї адреси або недоступний. Час відключення чи відновлення за графіком черги не прогнозуємо.";
}

function clientLine(line, showSchedule = true) {
  const heading = `<div class="client-line__head"><h4>${esc(line.label || `Лінія ${line.id}`)}</h4>
      ${line.group ? `<span class="badge badge--accent">${esc(line.group_name || line.group)}</span><span class="muted small">${esc(line.group)}</span>` : '<span class="muted small">Постачальник ще не визначив чергу цієї лінії</span>'}</div>`;
  if (!showSchedule || line.schedule?.context_only === true) return `<section class="client-line card">${heading}</section>`;
  const schedule = line.schedule || {};
  const windows = schedule.time_zone || {};
  const slotMinutes = schedule.slot_minutes || 60;
  const now = kyivNow();
  const days = Object.values(schedule.days || {}).sort((a, b) => String(a.date).localeCompare(String(b.date)));
  const grid = renderScheduleGrid(days.map((day) => ({
    label: dayLabel(day.label) || fmtDate(day.date), secondary: day.label ? fmtDayMonth(day.date) : "",
    hours: day.hours, current: day.date === now.date, nowMinute: day.date === now.date ? now.minutes : null,
  })), windows, slotMinutes, "День");
  const links = line.group ? [
    { label: `Фактичний графік: ${line.group_name || line.group}`, about: "Регіональний графік черги на сьогодні й завтра." },
    { label: `Тижневий графік: ${line.group_name || line.group}`, about: "Тижневий шаблон постачальника для цієї черги." },
  ] : [];
  return `<section class="client-line card">
    ${heading}
    ${renderOutlook(scheduleOutlook(days, windows, slotMinutes, now), now)}
    ${grid ? `<details class="client-line__grid" open><summary>Графік лінії</summary>${grid}</details>` : ""}
    ${line.group ? `<ul class="endpoint-list endpoint-list--compact">${clientEndpoint(links[0], clientURL("/api/v1/today", { group: line.group }), "public")}${clientEndpoint(links[1], clientURL("/api/v1/schedule", { group: line.group }), "public")}</ul>` : ""}
  </section>`;
}

function clientFallbackSchedule(fallback, state) {
  if (!fallback || (state?.lines || []).some((line) => typeof line.group === "string" && line.group.trim())) return "";
  const groups = (Array.isArray(fallback.groups) ? fallback.groups : []).filter((group) => typeof group === "string" && group.trim());
  if (!groups.length) return "";
  const groupSource = typeof fallback.group_source?.name === "string" ? fallback.group_source.name : "резервне джерело";
  const scheduleSource = typeof fallback.schedule_source?.name === "string" ? fallback.schedule_source.name : "";
  const message = typeof fallback.message === "string" ? fallback.message : "";
  const showGrid = fallback.display_schedule === true && state?.schedule_applicable !== false;
  const lines = Array.isArray(fallback.lines) ? fallback.lines : [];
  const graphs = showGrid ? lines.map((line) => {
    const schedule = line.schedule || {};
    const days = Object.values(schedule.days || {}).sort((a, b) => String(a.date).localeCompare(String(b.date)));
    const grid = renderScheduleGrid(days.map((day) => ({ label: day.label || fmtDate(day.date), hours: day.hours })),
      schedule.time_zone || {}, schedule.slot_minutes || 60, "День");
    return grid ? `<div class="client-line"><h4>${esc(line.group_name || line.group || groups.join(", "))}</h4>${grid}</div>` : "";
  }).join("") : "";
  return `<section class="client-section"><div class="card client-fallback">
    <h3>Черга потребує підтвердження ДТЕК</h3>
    <p>${esc(groups.join(", "))} · джерело черги: ${esc(groupSource)}</p>
    ${message ? `<p class="alert alert--info">${esc(message)}</p>` : ""}
    <p class="small muted">Довідкова черга не підтверджує стан електропостачання будинку. Час відключення чи відновлення за нею не прогнозуємо.</p>
    ${scheduleSource ? `<p class="small muted">Джерело графіка: ${esc(scheduleSource)}</p>` : ""}
    ${graphs}
  </div></section>`;
}

function clientRenderResult(detail) {
  const subscription = detail.subscription, snapshot = detail.snapshot;
  const state = snapshot?.state || {};
  const outage = state.outage || {};
  const address = clientSubscriptionAddress(subscription);
  const source = clientSourceInfo();
  const path = `/api/v1/subscriptions/${encodeURIComponent(subscription.id)}`;
  const tracking = subscription.archived ? "Підписку архівовано; збережені дані та історія доступні"
    : subscription.enabled ? "Адреса відстежується автоматично" : "Відстеження адреси призупинено";
  const tone = outage.reported === true ? "outage" : outage.reported === false ? "clear" : "unknown";
  const stateURL = clientURL(`${path}/state`);
  const lines = state.lines || [];
  const showSchedule = clientScheduleAvailable(state);
  const scheduleNote = clientScheduleNote(state);
  const dataStatus = detail.data_status || snapshot?.data_status;
  const dataNote = ["retained", "pending"].includes(dataStatus?.status) && typeof dataStatus.message === "string" ? dataStatus.message.trim() : "";
  const fallbackSchedule = clientFallbackSchedule(detail.schedule_fallback || snapshot?.schedule_fallback, state);
  client$("clientResult").innerHTML = `<div class="card result-card">
      <div class="result-card__head">
        <div>
          <p class="eyebrow">${esc(source ? `${source.name} · ${source.provider}` : "Ваша адреса")} · ID підписки ${esc(subscription.id)}</p>
          <h2 id="clientResultTitle" tabindex="-1">${esc(subscription.label || address)}</h2>
          ${subscription.label ? `<p class="muted">${esc(address)}</p>` : ""}
        </div>
        <span class="badge ${subscription.archived ? "" : subscription.enabled ? "badge--ok" : "badge--warn"}">${subscription.archived ? "Архів" : subscription.enabled ? "Відстежується" : "На паузі"}</span>
      </div>
      <div class="result-status result-status--${tone}">
        <p>${esc(state.summary || "Дані адреси ще не отримано. Посилання на підписку вже доступні.")}</p>
        <p class="result-status__meta">${esc(tracking)} · остання перевірка: ${esc(fmtShortTime(subscription.last_checked_at || subscription.last_checked))}</p>
        ${dataNote ? `<p class="result-status__error">${esc(dataNote)}</p>` : subscription.last_error || snapshot?.is_stale ? `<p class="result-status__error">Показано останні збережені дані. ${esc(subscription.last_error || "Інформація може бути застарілою.")}</p>` : ""}
        ${scheduleNote ? `<p class="alert alert--info">${esc(scheduleNote)}</p>` : ""}
        ${state.schedule_source?.kind === "fallback" ? '<p class="alert alert--info">Графік черги отримано з резервного джерела outage-data-ua. Статус будинку — з останньої перевірки ДТЕК.</p>' : ""}
      </div>
    </div>
    <section class="client-section">
      <div class="client-section__head">
        <div>
          <h3>Посилання на адресу</h3>
          <p class="muted">Прив’язані до будинку й покажуть нову чергу, якщо постачальник її змінить. Працюють лише з авторизацією: у браузері — після входу в адмінку, в автоматизаціях — із заголовком <code>Authorization: Bearer &lt;токен&gt;</code>, краще з токеном лише для читання <code>POWER_API_TOKEN</code>.</p>
        </div>
        <button type="button" class="btn btn--sm" data-copy-all>Копіювати всі</button>
      </div>
      <ul class="endpoint-list">${CLIENT_ENDPOINTS.map((item) => clientEndpoint(item, clientURL(item.key ? `${path}/${item.key}` : path), "private")).join("")}</ul>
      <details class="client-example"><summary>Приклад запиту з терміналу</summary><pre class="code">curl -s -H "Authorization: Bearer &lt;токен&gt;" "${esc(stateURL)}"</pre>
        <p class="client-example__note">Замість <code>&lt;токен&gt;</code> підставте значення <code>POWER_API_TOKEN</code> (лише читання) або пароль адміністратора — він потрібен лише скриптам, що змінюють дані.</p></details>
    </section>
    ${lines.length ? `<section class="client-section">
      <div class="client-section__head"><div>
        <h3>Лінії живлення та черги</h3>
        ${showSchedule ? '<p class="muted">Графіки нижче — регіональні графіки поточних черг. Якщо черга зміниться, використовуйте посилання на адресу вище. Посилання на графіки черг публічні, без пароля: вхід і заголовок для них не потрібні.</p>' : ""}
      </div></div>
      ${lines.map((line) => clientLine(line, showSchedule)).join("")}
    </section>` : ""}${fallbackSchedule}`;
  client$("clientResult").hidden = false;
}

function clientShowResult(detail) {
  clientRenderResult(detail);
  clientRememberSaved(detail.subscription);
  clientUpdateLinks(detail.subscription);
  clientNotice("Посилання готові: відкрийте потрібні дані або скопіюйте посилання.");
  client$("clientResult").scrollIntoView?.({ behavior: "smooth", block: "start" });
  client$("clientResultTitle")?.focus?.({ preventScroll: true });
  revealNow(client$("clientResult"));
}

async function clientGetLinks(event) {
  event.preventDefault();
  if (clientState.submitting || client$("clientSubmit").disabled) return;
  const address = clientAddress(), generation = clientState.generation;
  const request = ++clientState.submitRequest, controller = clientState.controller;
  clientState.submitting = true; clientUpdateSubmit(); clientNotice("Отримуємо дані обраної адреси…");
  const current = () => request === clientState.submitRequest && generation === clientState.generation && controller === clientState.controller;
  try {
    const listing = await clientJSON("/api/v1/subscriptions", { include_archived: true });
    if (!current()) return;
    const matching = (listing.subscriptions || []).filter((item) => item.source_id === clientState.source
      && item.settlement === address.settlement && item.street === address.street && item.building === address.building);
    const existing = matching.find((item) => !item.archived) || matching[0];
    const detail = existing
      ? await clientJSON(`/api/v1/subscriptions/${encodeURIComponent(existing.id)}`)
      : await clientJSON("/api/v1/subscriptions", null, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(address) });
    if (!current()) return;
    clientShowResult(detail);
  } catch (error) {
    if (error.name !== "AbortError" && current()) clientNotice(`Не вдалося отримати посилання: ${error.message}`, true);
  } finally {
    if (request === clientState.submitRequest && controller === clientState.controller) { clientState.submitting = false; clientUpdateSubmit(); }
  }
}

async function clientCopyLink(event) {
  const all = event.target.closest("[data-copy-all]");
  const button = all || event.target.closest("[data-copy]");
  if (!button) return;
  const items = all ? [...client$("clientResult").querySelectorAll(".endpoint")] : [button.closest(".endpoint")];
  const text = all
    ? items.map((item) => `${item.dataset.label}: ${item.dataset.endpoint}`).join("\n")
    : items[0].dataset.endpoint;
  const copied = await copyText(text);
  client$("clientCopyStatus").textContent = copied
    ? (all ? "Усі посилання скопійовано." : "Посилання скопійовано.")
    : "Не вдалося скопіювати автоматично — виділіть посилання вручну.";
  if (!copied && !all) {
    const range = document.createRange();
    range.selectNodeContents(items[0].querySelector(".endpoint__url"));
    getSelection().removeAllRanges();
    getSelection().addRange(range);
  }
  const label = button.dataset.label || button.textContent;
  button.dataset.label = label;
  button.textContent = copied ? "Скопійовано ✓" : "Виділіть вручну";
  button.classList.toggle("is-done", copied);
  clearTimeout(button._t);
  button._t = setTimeout(() => { button.textContent = label; button.classList.remove("is-done"); }, 1800);
}

/* «Вийти»: спільний adminLogout із common.js; помилку показуємо в рядку стану форми. */
function clientLogout() {
  return adminLogout((message) => {
    clientNotice(message, true);
    client$("clientLookupStatus").scrollIntoView?.({ block: "nearest" });
  });
}

async function clientBoot() {
  client$("adminLogout").addEventListener("click", clientLogout);
  client$("clientSource").addEventListener("change", clientChangeSource);
  client$("clientForm").addEventListener("submit", clientGetLinks);
  client$("clientBuilding").addEventListener("change", () => {
    clientClearResult(); clientUpdateSubmit();
    if (client$("clientBuilding").value) {
      clientNotice("Натисніть «Отримати посилання».");
      client$("clientSubmit").focus();
    }
  });
  client$("clientSettlement").addEventListener("change", () => {
    clientClearResult(); clientClearBuildings(); clientState.optionalStreet = false;
    client$("clientStreet").value = ""; client$("clientStreet").disabled = !client$("clientSettlement").value;
    client$("clientStreet").required = true; client$("clientStreet").placeholder = "Почніть вводити назву вулиці…";
    client$("clientStreets").innerHTML = ""; clientLoadStreets();
    if (client$("clientSettlement").value) client$("clientStreet").focus();
  });
  const search = debounce(clientLoadStreets, 300);
  client$("clientStreet").addEventListener("input", () => { clientClearResult(); clientClearBuildings(); clientState.streetRequest += 1; search(); });
  // Будинки запитуємо лише для вулиці з довідника, а не для частини назви.
  client$("clientStreet").addEventListener("change", () => {
    if (clientState.streets.includes(client$("clientStreet").value.trim())) clientLoadBuildings();
  });
  client$("clientResult").addEventListener("click", clientCopyLink);
  client$("clientSavedList").addEventListener("click", (event) => {
    const button = event.target.closest("[data-saved]");
    if (button) clientOpenSaved(Number(button.dataset.saved));
  });
  for (const id of ["clientSettlement", "clientStreet", "clientBuilding"]) enhanceCombobox(client$(id));
  initThemeToggle(client$("themeToggle"));

  const params = new URLSearchParams(location.search);
  if (params.has("street") || params.has("building")) {
    clientState.prefill = { settlement: params.get("settlement") || "", street: params.get("street") || "", building: params.get("building") || "" };
    if (!clientState.prefill.building) clientState.prefill = null;
  }
  try {
    const data = await clientJSON("/api/v1/sources"); clientState.sources = data.sources;
    client$("clientSource").innerHTML = data.sources.map((source) => `<option value="${esc(source.id)}">${esc(source.name)} · ${esc(source.provider)}</option>`).join("");
    let saved = null;
    try { saved = localStorage.getItem("power_source"); } catch { /* Сховище недоступне. */ }
    const wanted = params.get("source") || saved;
    client$("clientSource").value = data.sources.some((item) => item.id === wanted) ? wanted : data.default_source;
    client$("clientSource").disabled = false; await clientChangeSource();
  } catch (error) { if (error.name !== "AbortError") clientNotice(`Не вдалося завантажити джерела: ${error.message}`, true); }
}

document.addEventListener("DOMContentLoaded", clientBoot);
