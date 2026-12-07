/* Telegram session and newly issued credentials live only in this page's memory. */
"use strict";

const tgState = {
  session: "", user: null, subscriptions: [], sources: [], catalogVersion: 0,
  loading: false, refreshPromise: null, refreshQueued: false,
  adding: false, secretBusy: false, mqtt: null,
  apiTokenEdited: false, apiPathEdited: false, apiBodyEdited: false, apiBusy: false,
};
const tg$ = (id) => document.getElementById(id);

const TG_API_ENDPOINTS = [
  { key: "subscriptions", method: "GET", label: "Мої адреси та графіки",
    about: "Усі ваші збережені адреси разом зі станом відключень, лініями живлення, чергами та погодинними графіками.",
    path: () => "/api/client/subscriptions" },
  { key: "subscription_state", method: "GET", label: "Стан і графік однієї адреси",
    about: "Нормалізований стан обраної адреси за ID: чи є відключення зараз, лінії живлення, черги та графік. Рекомендовано для автоматизацій.",
    path: (ctx) => `/api/client/subscriptions/${encodeURIComponent(ctx.id)}/state` },
  { key: "subscription_detail", method: "GET", label: "Підписка та стан адреси за ID",
    about: "Повна інформація про збережену адресу, стан відстеження та останні отримані дані.",
    path: (ctx) => `/api/client/subscriptions/${encodeURIComponent(ctx.id)}` },
  { key: "me", method: "GET", label: "Профіль і ліміт адрес",
    about: "Ваш обліковий запис Telegram, поточна кількість збережених адрес, ліміт і наявність токена.",
    path: () => "/api/client/me" },
  { key: "sources", method: "GET", label: "Доступні регіони та постачальники",
    about: "Перелік активних джерел ДТЕК, які підтримують адресні підписки.",
    path: () => "/api/client/sources" },
  { key: "settlements", method: "GET", label: "Населені пункти регіону",
    about: "Довідник населених пунктів обраного регіону та ознака required.",
    path: (ctx) => `/api/client/address/settlements?${new URLSearchParams({ source: ctx.source })}` },
  { key: "streets", method: "GET", label: "Пошук вулиць у довіднику",
    about: "Перелік точних назв вулиць для обраного регіону та населеного пункту з фільтром пошуку q.",
    path: (ctx) => `/api/client/address/streets?${new URLSearchParams({ source: ctx.source, settlement: ctx.settlement, q: ctx.street })}` },
  { key: "buildings", method: "GET", label: "Будинки на вулиці",
    about: "Перелік номерів будинків для обраної вулиці з довідника постачальника.",
    path: (ctx) => `/api/client/address/buildings?${new URLSearchParams({ source: ctx.source, settlement: ctx.settlement, street: ctx.street })}` },
  { key: "notifications", method: "GET", label: "Сповіщення про адреси",
    about: "Системні повідомлення щодо ваших підписок, зокрема про зміни в довіднику вулиць.",
    path: () => "/api/client/notifications?unread_only=true" },
  { key: "mqtt", method: "GET", label: "Параметри доступу MQTT",
    about: "Статус MQTT-брокера, сервер, порт, логін і ваш topic для отримання змін без опитування API.",
    path: () => "/api/client/mqtt" },
  { key: "subscribe", method: "POST", label: "Додати адресу",
    about: "Створює нову підписку в межах вашого ліміту адрес. Тіло запиту передається у форматі JSON.",
    path: () => "/api/client/subscriptions",
    body: (ctx) => ({ source: ctx.source, settlement: ctx.settlement, street: ctx.street, building: ctx.building, label: ctx.label }) },
  { key: "update_subscription", method: "PATCH", label: "Змінити назву або призупинити адресу",
    about: "Оновлює вашу назву адреси (label) та/або вмикає чи призупиняє відстеження (enabled).",
    path: (ctx) => `/api/client/subscriptions/${encodeURIComponent(ctx.id)}`,
    body: (ctx) => ({ label: ctx.label, enabled: ctx.enabled }) },
  { key: "delete_subscription", method: "DELETE", label: "Видалити адресу",
    about: "Видаляє підписку з вашого кабінету та звільняє місце в ліміті адрес.",
    path: (ctx) => `/api/client/subscriptions/${encodeURIComponent(ctx.id)}` },
  { key: "ack_notification", method: "POST", label: "Підтвердити прочитання сповіщення",
    about: "Позначає сповіщення за його ID як прочитане.",
    path: () => "/api/client/notifications/1/ack" },
];

function tgNode(tag, text, className) {
  const element = document.createElement(tag);
  if (text !== undefined && text !== null) element.textContent = String(text);
  if (className) element.className = className;
  return element;
}

function tgNotice(id, text, error = false) {
  const box = tg$(id);
  box.textContent = text || "";
  box.classList.toggle("is-error", Boolean(text && error));
}

function tgApiContext() {
  const first = tgState.subscriptions[0];
  return {
    id: first?.id || 1,
    source: tg$("tgSource").value || first?.source_id || tgState.sources[0]?.id || "dtek-kyiv",
    settlement: tg$("tgSettlement").value || first?.settlement || "",
    street: tg$("tgStreet").value || first?.street || "вул. Хрещатик",
    building: tg$("tgBuilding").value || first?.building || "1",
    label: tg$("tgLabel").value.trim() || first?.label || "Дім",
    enabled: first ? Boolean(first.enabled) : true,
  };
}

function tgSyncApiToken() {
  const issued = tg$("tgTokenValue").value.trim();
  if (issued) tg$("tgApiToken").value = issued;
  else if (!tgState.apiTokenEdited) tg$("tgApiToken").value = tgState.session || "";
}

function tgActiveToken() {
  if (tgState.apiTokenEdited) return tg$("tgApiToken").value.trim();
  return tg$("tgTokenValue").value.trim() || tg$("tgApiToken").value.trim() || tgState.session || "";
}

function tgInitApiSelect() {
  const select = tg$("tgApiEndpoint");
  if ((select.options || select.children).length) return;
  for (const [index, item] of TG_API_ENDPOINTS.entries()) {
    const option = tgNode("option", `${item.method} ${item.path(tgApiContext()).split("?")[0]} — ${item.label}`);
    option.value = item.key;
    if (index === 0) option.selected = true;
    select.append(option);
  }
}

function tgCurrentApiSpec() {
  tgInitApiSelect();
  const key = tg$("tgApiEndpoint").value;
  return TG_API_ENDPOINTS.find((item) => item.key === key) || TG_API_ENDPOINTS[0];
}

function tgUpdateApiPreview() {
  tgInitApiSelect();
  const spec = tgCurrentApiSpec();
  const ctx = tgApiContext();
  const path = tg$("tgApiPath").value.trim() || spec.path(ctx);
  const active = tgActiveToken();
  const token = active || "YOUR_API_TOKEN";
  const hasBody = typeof spec.body === "function" && !tg$("tgApiBodyField").hidden;
  const body = hasBody ? tg$("tgApiBody").value.trim() : "";
  const url = `${location.origin}${path.startsWith("/") ? path : `/${path}`}`;
  const lines = [`${spec.method} ${url}`, `Authorization: Bearer ${token}`];
  if (body) lines.push("Content-Type: application/json", "", body);
  const curl = [`curl -s -X ${spec.method} "${url}"`, `  -H "Authorization: Bearer ${token}"`];
  if (body) {
    let compact = body;
    try { compact = JSON.stringify(JSON.parse(body)); } catch { /* Keep user input as-is in preview. */ }
    curl.push('  -H "Content-Type: application/json"', `  -d '${compact.replace(/'/g, "'\\''")}'`);
  }
  lines.push("", curl.join(" \\\n"));
  tg$("tgApiExample").textContent = lines.join("\n");
  tg$("tgApiTokenNote").textContent = tg$("tgTokenValue").value.trim() || token.startsWith("dtek_api_")
    ? "Підставлено ваш особистий токен API."
    : active
      ? "Підставлено токен поточної сесії Telegram — запити можна виконувати одразу. Для постійних інтеграцій створіть особистий токен вище."
      : "Створіть особистий токен вище або вставте збережений токен у поле.";
}

function tgSelectApiEndpoint(key, resetEdits = true) {
  tgInitApiSelect();
  const select = tg$("tgApiEndpoint");
  const spec = TG_API_ENDPOINTS.find((item) => item.key === key) || TG_API_ENDPOINTS[0];
  select.value = spec.key;
  for (const option of select.options || select.children) {
    option.selected = option.value === spec.key;
  }
  select._combo?.sync();
  const ctx = tgApiContext();
  if (resetEdits || !tgState.apiPathEdited || !tg$("tgApiPath").value) {
    tg$("tgApiPath").value = spec.path(ctx);
    if (resetEdits) tgState.apiPathEdited = false;
  }
  const hasBody = typeof spec.body === "function";
  tg$("tgApiBodyField").hidden = !hasBody;
  if (!hasBody) {
    tg$("tgApiBody").value = "";
    tgState.apiBodyEdited = false;
  } else if (resetEdits || !tgState.apiBodyEdited || !tg$("tgApiBody").value) {
    tg$("tgApiBody").value = JSON.stringify(spec.body(ctx), null, 2);
    if (resetEdits) tgState.apiBodyEdited = false;
  }
  tgUpdateApiPreview();
}

function tgRenderApiDocs() {
  tgInitApiSelect();
  tgSyncApiToken();
  tgSelectApiEndpoint(tg$("tgApiEndpoint").value || TG_API_ENDPOINTS[0].key, false);
  const root = tg$("tgApiEndpoints");
  root.replaceChildren();
  const ctx = tgApiContext();
  for (const item of TG_API_ENDPOINTS) {
    const card = tgNode("article", null, "tg-api-item");
    const head = tgNode("div", null, "tg-api-head");
    head.append(tgNode("span", item.method, "tg-method"), tgNode("strong", item.label));
    card.append(head, tgNode("code", item.path(ctx), "tg-api-path"), tgNode("p", item.about, "small muted"));
    const actions = tgNode("div", null, "tg-actions");
    actions.append(tgButton("Підставити", "btn btn--sm", async () => {
      tgSelectApiEndpoint(item.key, true);
      tg$("tgApiPath").focus();
    }));
    if (item.method === "GET") {
      actions.append(tgButton("Виконати", "btn btn--sm btn--primary", async () => {
        tgSelectApiEndpoint(item.key, true);
        await tgRunApi();
      }));
    }
    card.append(actions);
    root.append(card);
  }
}

async function tgRunApi() {
  if (tgState.apiBusy) return;
  tgInitApiSelect();
  const spec = tgCurrentApiSpec();
  const path = tg$("tgApiPath").value.trim() || spec.path(tgApiContext());
  if (!/^\/api\/client(?:\/|$|\?)/.test(path) || path.includes("..")) {
    tg$("tgApiResult").hidden = false;
    tgNotice("tgApiStatus", "Запити на цій сторінці дозволені лише до маршрутів /api/client/…", true);
    tg$("tgApiResponse").textContent = "";
    return;
  }
  const token = tgActiveToken();
  if (!token) {
    tg$("tgApiResult").hidden = false;
    tgNotice("tgApiStatus", "Вкажіть або створіть токен для авторизації запиту.", true);
    tg$("tgApiResponse").textContent = "";
    return;
  }
  const headers = { Accept: "application/json", Authorization: `Bearer ${token}` };
  const options = { method: spec.method, headers, credentials: "omit", cache: "no-store" };
  if (typeof spec.body === "function" && !tg$("tgApiBodyField").hidden) {
    const rawBody = tg$("tgApiBody").value.trim();
    if (rawBody) {
      let parsed;
      try { parsed = JSON.parse(rawBody); } catch {
        tg$("tgApiResult").hidden = false;
        tgNotice("tgApiStatus", "Некоректний JSON у тілі запиту.", true);
        tg$("tgApiResponse").textContent = "";
        return;
      }
      headers["Content-Type"] = "application/json";
      options.body = JSON.stringify(parsed);
    }
  }
  tgState.apiBusy = true;
  tg$("tgApiRun").disabled = true;
  tg$("tgApiResult").hidden = false;
  tgNotice("tgApiStatus", `Виконуємо ${spec.method} ${path}…`);
  try {
    const response = await fetch(path, options);
    let data = null;
    try { data = await response.json(); } catch { /* Empty or non-JSON response. */ }
    tgNotice("tgApiStatus", `HTTP ${response.status} · ${spec.method} ${path}`, !response.ok);
    tg$("tgApiResponse").textContent = data !== null
      ? JSON.stringify(data, null, 2)
      : response.status === 204 ? "// 204 No Content" : `// HTTP ${response.status}`;
    if (response.ok && spec.method !== "GET" && path.startsWith("/api/client/subscriptions") && tgState.session) {
      await tgRefresh();
    }
  } catch (error) {
    tgNotice("tgApiStatus", error.message || "Не вдалося виконати запит.", true);
    tg$("tgApiResponse").textContent = "";
  } finally {
    tgState.apiBusy = false;
    tg$("tgApiRun").disabled = false;
  }
}

async function tgCopyApiExample() {
  const text = tg$("tgApiExample").textContent;
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    tg$("tgApiResult").hidden = false;
    tgNotice("tgApiStatus", "Приклад запиту скопійовано.");
  } catch {
    tg$("tgApiResult").hidden = false;
    tgNotice("tgApiStatus", "Автокопіювання недоступне. Скопіюйте приклад вручну.");
  }
}

function tgClearSecret(kind) {
  tg$(kind === "mqtt" ? "tgMqttPassword" : "tgTokenValue").value = "";
  tg$(kind === "mqtt" ? "tgMqttSecret" : "tgTokenSecret").hidden = true;
  if (kind !== "mqtt") {
    tgState.apiTokenEdited = false;
    tgSyncApiToken();
    tgUpdateApiPreview();
  }
}

function tgExpired() {
  tgState.session = "";
  tgState.user = null;
  tgClearSecret("token"); tgClearSecret("mqtt");
  tg$("tgApiResult").hidden = true;
  tg$("tgApiResponse").textContent = "";
  tgNotice("tgApiStatus", "");
  tg$("tgWorkspace").hidden = true;
  tg$("tgQuota").hidden = true;
  tgNotice("tgStatus", "Сесію завершено. Закрийте й знову відкрийте застосунок у Telegram.", true);
}

async function tgRequest(path, options = {}) {
  const headers = { Accept: "application/json" };
  if (tgState.session) headers.Authorization = `Bearer ${tgState.session}`;
  if (options.body !== undefined) headers["Content-Type"] = "application/json";
  const response = await fetch(path, { ...options, headers, credentials: "omit", cache: "no-store" });
  let data = null;
  try { data = await response.json(); } catch { /* Gateways can return HTML. */ }
  if (!response.ok) {
    if (response.status === 401 && tgState.session) tgExpired();
    throw new Error(typeof data?.detail === "string" ? data.detail : `Помилка запиту (HTTP ${response.status})`);
  }
  return data;
}

function tgCatalogURL(kind, extra = {}) {
  const params = new URLSearchParams({ source: tg$("tgSource").value, ...extra });
  return `/api/client/address/${kind}?${params}`;
}

function tgFillSelect(id, values, placeholder, includeEmpty = false) {
  const select = tg$(id);
  select.replaceChildren();
  if (!includeEmpty) {
    const empty = tgNode("option", placeholder);
    empty.value = ""; empty.disabled = true; empty.selected = true;
    select.append(empty);
  }
  for (const value of values) {
    const option = tgNode("option", value === "" ? "Увесь населений пункт" : id === "tgBuilding" ? buildingLabel(value) : value);
    option.value = String(value); select.append(option);
  }
  select.disabled = !values.length;
}

function tgResetBelow(level) {
  if (level <= 0) tgFillSelect("tgSettlement", [], "Спочатку оберіть регіон");
  if (level <= 1) tgFillSelect("tgStreet", [], "Спочатку оберіть населений пункт");
  tgFillSelect("tgBuilding", [], "Спочатку оберіть вулицю");
  tgUpdateAdd();
}

function tgUpdateAdd() {
  const user = tgState.user;
  tg$("tgAdd").disabled = !user || tgState.adding || !tg$("tgBuilding").value || user.address_count >= user.address_limit;
}

async function tgLoadSettlements() {
  const version = ++tgState.catalogVersion;
  tgResetBelow(0); tgNotice("tgFormStatus", "Завантаження населених пунктів…");
  try {
    const data = await tgRequest(tgCatalogURL("settlements"));
    if (version !== tgState.catalogVersion) return;
    const required = data.required !== false;
    tg$("tgSettlementField").hidden = !required;
    tg$("tgSettlement").required = required;
    tgFillSelect("tgSettlement", required ? data.settlements || [] : [""], "Оберіть населений пункт", !required);
    tgNotice("tgFormStatus", required && !data.settlements?.length ? "Адресний довідник поки не готовий. Спробуйте пізніше." : "");
    if (!required) await tgLoadStreets();
  } catch (error) { if (version === tgState.catalogVersion) tgNotice("tgFormStatus", error.message, true); }
}

async function tgLoadStreets() {
  const version = ++tgState.catalogVersion;
  tgResetBelow(1); tgNotice("tgFormStatus", "Завантаження вулиць…");
  try {
    const data = await tgRequest(tgCatalogURL("streets", { settlement: tg$("tgSettlement").value, limit: "5000" }));
    if (version !== tgState.catalogVersion) return;
    const optional = data.street_optional === true;
    tg$("tgStreetField").hidden = optional;
    tg$("tgStreet").required = !optional;
    tgFillSelect("tgStreet", optional ? [""] : data.streets || [], "Оберіть вулицю", optional);
    tgNotice("tgFormStatus", !optional && !data.streets?.length ? "У цьому населеному пункті вулиць поки немає." : "");
    if (optional) await tgLoadBuildings();
  } catch (error) { if (version === tgState.catalogVersion) tgNotice("tgFormStatus", error.message, true); }
}

async function tgLoadBuildings() {
  const version = ++tgState.catalogVersion;
  tgResetBelow(2); tgNotice("tgFormStatus", "Завантаження будинків…");
  try {
    const data = await tgRequest(tgCatalogURL("buildings", { settlement: tg$("tgSettlement").value, street: tg$("tgStreet").value }));
    if (version !== tgState.catalogVersion) return;
    tgFillSelect("tgBuilding", sortBuildings(data.buildings || []), "Оберіть будинок");
    const unconfirmed = new Set(data.unconfirmed_buildings || []);
    for (const option of tg$("tgBuilding").options || tg$("tgBuilding").children) {
      if (unconfirmed.has(option.value)) option.textContent += " (резервний довідник)";
    }
    tgNotice("tgFormStatus", data.buildings?.length ? "" : "Будинків за цією адресою не знайдено.");
    tgUpdateAdd();
  } catch (error) { if (version === tgState.catalogVersion) tgNotice("tgFormStatus", error.message, true); }
}

async function tgLoadSources() {
  const data = await tgRequest("/api/client/sources");
  tgState.sources = data.sources || [];
  const select = tg$("tgSource"); select.replaceChildren();
  for (const source of tgState.sources) {
    const option = tgNode("option", source.name || source.label || source.id);
    option.value = source.id; select.append(option);
  }
  select.disabled = !tgState.sources.length;
  if (tgState.sources.length) await tgLoadSettlements();
  else tgNotice("tgFormStatus", "Джерела для адрес поки не налаштовано.");
}

function tgRenderUser() {
  const user = tgState.user;
  if (!user) return;
  tg$("tgIdentity").textContent = [user.first_name, user.last_name].filter(Boolean).join(" ") || `Telegram ${user.telegram_id}`;
  tg$("tgQuota").textContent = `${user.address_count} / ${user.address_limit}`;
  tg$("tgQuota").hidden = false;
  tg$("tgLimitNote").textContent = user.address_count >= user.address_limit
    ? `Збережено ${user.address_count} з ${user.address_limit} адрес. Видаліть зайву адресу або зверніться до адміністратора для збільшення ліміту.`
    : `Можна зберегти ${user.address_limit} адрес. Призупинені адреси також враховуються в ліміті.`;
  tg$("tgTokenStatus").textContent = user.has_api_token ? "Токен уже створено. Для безпеки його значення повторно не показуємо." : "У вас ще немає токена API.";
  tg$("tgIssueToken").textContent = user.has_api_token ? "Створити новий токен" : "Створити токен";
  tg$("tgRevokeToken").hidden = !user.has_api_token;
  tgRenderApiDocs();
  tgUpdateAdd();
}

function tgAddressText(subscription) {
  return [subscription.settlement, subscription.street, buildingLabel(subscription.building)].filter(Boolean).join(", ");
}

function tgScheduleAvailable(state) {
  const availability = state?.schedule_status?.availability;
  return state?.schedule_applicable !== false && (!availability || availability === "available")
    && !(state?.lines || []).some((line) => line.schedule?.context_only === true);
}

function tgScheduleNote(state) {
  if (tgScheduleAvailable(state)) return "";
  const message = state?.schedule_status?.message;
  return typeof message === "string" && message.trim() ? message.trim()
    : "Погодинний графік зараз не застосовується до цієї адреси або недоступний. Час відключення чи відновлення за графіком черги не прогнозуємо.";
}

function tgRenderLine(line, showSchedule = true) {
  const box = tgNode("section", null, "tg-line");
  box.append(tgNode("h4", [line.label || `Лінія ${line.id}`, line.group_name || line.group].filter(Boolean).join(" · ")));
  if (!showSchedule || line.schedule?.context_only === true) return box;
  const schedule = line.schedule || {};
  const now = kyivNow();
  const days = Object.values(schedule.days || {}).sort((a, b) => String(a.date).localeCompare(String(b.date)));
  const outlook = scheduleOutlook(days, schedule.time_zone || {}, schedule.slot_minutes || 60, now);
  const outlookBox = tgNode("div");
  // Shared renderers escape every provider-controlled string before producing markup.
  outlookBox.innerHTML = renderOutlook(outlook, now);
  box.append(outlookBox);
  const grid = tgNode("div");
  grid.innerHTML = renderScheduleGrid(days.map((day) => ({ label: day.label || fmtDate(day.date), hours: day.hours,
    current: day.date === now.date, nowMinute: day.date === now.date ? now.minutes : null })), schedule.time_zone || {}, schedule.slot_minutes || 60, "День");
  if (grid.innerHTML) box.append(grid);
  else box.append(tgNode("p", "Постачальник ще не опублікував графік для цієї лінії.", "small muted"));
  return box;
}

function tgRenderFallbackSchedule(fallback, state) {
  if (!fallback || (state?.lines || []).some((line) => typeof line.group === "string" && line.group.trim())) return null;
  const groups = (Array.isArray(fallback.groups) ? fallback.groups : []).filter((group) => typeof group === "string" && group.trim());
  if (!groups.length) return null;
  const box = tgNode("section", null, "tg-line tg-fallback");
  box.append(tgNode("h4", "Черга потребує підтвердження ДТЕК"));
  const groupSource = typeof fallback.group_source?.name === "string" ? fallback.group_source.name : "резервне джерело";
  box.append(tgNode("p", `${groups.join(", ")} · джерело черги: ${groupSource}`, "small"));
  if (typeof fallback.message === "string" && fallback.message) box.append(tgNode("p", fallback.message, "alert alert--info"));
  box.append(tgNode("p", "Довідкова черга не підтверджує стан електропостачання будинку. Час відключення чи відновлення за нею не прогнозуємо.", "small muted"));
  if (typeof fallback.schedule_source?.name === "string") box.append(tgNode("p", `Джерело графіка: ${fallback.schedule_source.name}`, "small muted"));
  if (fallback.display_schedule === true && state?.schedule_applicable !== false) {
    for (const line of Array.isArray(fallback.lines) ? fallback.lines : []) {
      const schedule = line.schedule || {};
      const days = Object.values(schedule.days || {}).sort((a, b) => String(a.date).localeCompare(String(b.date)));
      const grid = tgNode("div");
      grid.innerHTML = renderScheduleGrid(days.map((day) => ({ label: day.label || fmtDate(day.date), hours: day.hours })),
        schedule.time_zone || {}, schedule.slot_minutes || 60, "День");
      if (grid.innerHTML) {
        box.append(tgNode("p", line.group_name || line.group || groups.join(", "), "small"));
        box.append(grid);
      }
    }
  }
  return box;
}

function tgButton(label, className, action) {
  const button = tgNode("button", label, className);
  button.type = "button";
  button.addEventListener("click", async () => {
    if (button.disabled) return;
    button.disabled = true;
    try { await action(); } catch (error) { tgNotice("tgStatus", error.message, true); }
    finally { button.disabled = false; }
  });
  return button;
}

function tgCatalogPresenceNote(presence) {
  return presence?.status === "missing"
    ? "Вулиці немає в останньому довіднику ДТЕК. Вашу підписку та останні отримані дані збережено."
    : "";
}

function tgRenderSubscriptions() {
  const root = tg$("tgSubscriptions"); root.replaceChildren();
  tg$("tgEmpty").hidden = tgState.subscriptions.length !== 0;
  for (const subscription of tgState.subscriptions) {
    const card = tgNode("article", null, "tg-address");
    card.append(tgNode("h3", subscription.label || tgAddressText(subscription)));
    if (subscription.label) card.append(tgNode("p", tgAddressText(subscription), "tg-address-meta"));
    const source = tgState.sources.find((item) => item.id === subscription.source_id);
    card.append(tgNode("p", source?.name || subscription.source_id, "tg-address-meta"));
    const catalogNote = tgCatalogPresenceNote(subscription.catalog_presence);
    if (catalogNote) {
      const note = tgNode("p", catalogNote, "alert alert--info");
      note.dataset.catalogPresence = subscription.catalog_presence.status;
      card.append(note);
    }
    if (!subscription.enabled) card.append(tgNode("p", subscription.monitoring_note || "Відстеження призупинено; нижче — останні збережені дані.", "small muted"));
    if (subscription.monitoring_active === false && subscription.enabled) card.append(tgNode("p", subscription.monitoring_note || "Автоматичне відстеження тимчасово недоступне.", "small muted"));
    const dataStatus = subscription.data_status;
    const dataNote = ["retained", "pending"].includes(dataStatus?.status) && typeof dataStatus.message === "string" ? dataStatus.message.trim() : "";
    if (dataNote) card.append(tgNode("p", dataNote, "small muted"));
    else if (subscription.is_stale) card.append(tgNode("p", "Дані могли застаріти. Час перевірки наведено нижче.", "small muted"));
    if (subscription.state?.summary) card.append(tgNode("p", subscription.state.summary, "small"));
    const scheduleNote = tgScheduleNote(subscription.state);
    if (scheduleNote) card.append(tgNode("p", scheduleNote, "alert alert--info"));
    if (subscription.state?.schedule_source?.kind === "fallback") card.append(tgNode("p", "Графік черги отримано з резервного джерела outage-data-ua. Статус будинку — з останньої перевірки ДТЕК.", "alert alert--info"));
    if (subscription.last_checked_at || subscription.observed_at) card.append(tgNode("p", `Перевірено: ${fmtTime(subscription.last_checked_at || subscription.observed_at)}`, "tg-address-meta"));
    for (const line of subscription.state?.lines || []) card.append(tgRenderLine(line, tgScheduleAvailable(subscription.state)));
    const fallbackSchedule = tgRenderFallbackSchedule(subscription.schedule_fallback, subscription.state);
    if (fallbackSchedule) card.append(fallbackSchedule);
    if (!subscription.state && !dataNote) card.append(tgNode("p", "Очікуємо першу перевірку графіка.", "small muted"));
    const actions = tgNode("div", null, "tg-actions");
    actions.append(tgButton(subscription.enabled ? "Призупинити" : "Відновити", "btn btn--sm", async () => {
      await tgRequest(`/api/client/subscriptions/${subscription.id}`, { method: "PATCH", body: JSON.stringify({ enabled: !subscription.enabled }) });
      await tgRefresh();
    }));
    actions.append(tgButton("Змінити назву", "btn btn--sm", async () => {
      const value = window.prompt("Ваша назва адреси (до 100 символів):", subscription.label || "");
      if (value === null) return;
      const label = value.trim();
      if (label.length > 100) throw new Error("Назва адреси має містити не більше 100 символів.");
      await tgRequest(`/api/client/subscriptions/${subscription.id}`, { method: "PATCH", body: JSON.stringify({ label }) });
      await tgRefresh();
    }));
    actions.append(tgButton("Видалити", "btn btn--sm btn--danger", async () => {
      if (!window.confirm(`Видалити адресу «${subscription.label || tgAddressText(subscription)}»?`)) return;
      await tgRequest(`/api/client/subscriptions/${subscription.id}`, { method: "DELETE" });
      await tgRefresh();
    }));
    card.append(actions); root.append(card);
  }
  tgRenderApiDocs();
}

function tgRefresh() {
  if (!tgState.session) return Promise.resolve();
  tgState.refreshQueued = true;
  if (tgState.refreshPromise) return tgState.refreshPromise;
  tgState.loading = true; tg$("tgReload").disabled = true;
  tgState.refreshPromise = (async () => {
    try {
      do {
        tgState.refreshQueued = false;
        const session = tgState.session;
        try {
          // Drain both reads before repeating, including when one fails. A
          // refresh requested after a mutation invalidates this whole batch.
          const results = await Promise.allSettled([tgRequest("/api/client/me"), tgRequest("/api/client/subscriptions")]);
          if (tgState.session !== session) break;
          if (tgState.refreshQueued) continue;
          const failed = results.find((result) => result.status === "rejected");
          if (failed) throw failed.reason;
          const [user, data] = results.map((result) => result.value);
          tgState.user = user; tgState.subscriptions = data.subscriptions || [];
          tgRenderUser(); tgRenderSubscriptions();
          tgNotice("tgStatus", "");
          await tgLoadMqtt();
        } catch (error) {
          if (tgState.session === session && !tgState.refreshQueued) tgNotice("tgStatus", error.message, true);
        }
      } while (tgState.refreshQueued && tgState.session);
    } finally {
      tgState.refreshPromise = null; tgState.refreshQueued = false;
      tgState.loading = false; tg$("tgReload").disabled = false;
    }
  })();
  return tgState.refreshPromise;
}

async function tgAddAddress(event) {
  event.preventDefault();
  if (tgState.adding || tg$("tgAdd").disabled) return;
  tgState.adding = true; tgUpdateAdd();
  tgNotice("tgFormStatus", "Додаємо адресу та перевіряємо графік…");
  const body = { source: tg$("tgSource").value, settlement: tg$("tgSettlement").value,
    street: tg$("tgStreet").value, building: tg$("tgBuilding").value, label: tg$("tgLabel").value.trim() };
  try {
    await tgRequest("/api/client/subscriptions", { method: "POST", body: JSON.stringify(body) });
    tg$("tgLabel").value = "";
    await tgRefresh(); tgNotice("tgFormStatus", "Адресу додано.");
  } catch (error) { tgNotice("tgFormStatus", error.message, true); }
  finally { tgState.adding = false; tgUpdateAdd(); }
}

function tgRenderMqtt(info) {
  tgState.mqtt = info;
  const enabled = info?.enabled === true;
  tg$("tgMqttCredentials").disabled = !enabled || tgState.secretBusy;
  tg$("tgMqttCredentials").textContent = info?.enrolled ? "Створити новий пароль MQTT" : "Створити доступ MQTT";
  tg$("tgMqttRevoke").hidden = !info?.enrolled;
  tg$("tgMqttRevoke").disabled = tgState.secretBusy;
  tgNotice("tgMqttStatus", !enabled ? "Адміністратор ще не підключив MQTT-брокер. Після налаштування тут з’являться ваші параметри доступу."
    : info.pending ? "Налаштовуємо доступ до брокера…" : !info.connected ? "Брокер тимчасово недоступний. Сервер повторить підключення автоматично."
    : info.enrolled ? "MQTT готовий. Підпишіться на свій topic, щоб отримувати зміни." : "Брокер підключено. Створіть особистий доступ для Home Assistant або IoT.");
  const root = tg$("tgMqttInfo"); root.replaceChildren(); root.hidden = !enabled;
  if (enabled) {
    for (const [key, value] of [["Сервер", info.broker_host], ["Порт / TLS", `${info.broker_port} / увімкнено`], ["Користувач", info.username], ["Topic", info.topic], ["Доставка", "QoS 1 · retained"]]) {
      root.append(tgNode("dt", key), tgNode("dd", value || "—"));
    }
  }
}

async function tgLoadMqtt() {
  try { tgRenderMqtt(await tgRequest("/api/client/mqtt")); }
  catch (error) { tgNotice("tgMqttStatus", error.message, true); }
}

async function tgSecretAction(kind, revoke = false) {
  if (tgState.secretBusy || !tgState.user) return;
  const mqtt = kind === "mqtt";
  const existing = mqtt ? tgState.mqtt?.enrolled : tgState.user.has_api_token;
  if ((revoke || existing) && !window.confirm(revoke ? (mqtt ? "Відкликати доступ MQTT? Підключені пристрої втратять доступ до брокера." : "Відкликати токен? Клієнти з цим токеном втратять доступ.")
    : mqtt ? "Створити новий пароль MQTT? Оновіть його потім у Home Assistant та інших пристроях." : "Створити новий токен? Попередній токен одразу перестане працювати.")) return;
  tgState.secretBusy = true;
  tg$("tgIssueToken").disabled = true; tg$("tgRevokeToken").disabled = true; tg$("tgMqttCredentials").disabled = true;
  tg$("tgMqttRevoke").disabled = true;
  tgClearSecret(kind);
  try {
    const data = await tgRequest(mqtt ? "/api/client/mqtt/credentials" : "/api/client/token", { method: revoke ? "DELETE" : "POST" });
    if (mqtt) {
      if (revoke) await tgLoadMqtt();
      else {
        tgRenderMqtt(data);
        if (data.password) { tg$("tgMqttPassword").value = data.password; tg$("tgMqttSecret").hidden = false; }
      }
    } else {
      tgState.user.has_api_token = !revoke;
      if (data?.token) {
        tgState.apiTokenEdited = false;
        tg$("tgTokenValue").value = data.token;
        tg$("tgTokenSecret").hidden = false;
      }
      tgRenderUser();
    }
  } catch (error) { tgNotice(mqtt ? "tgMqttStatus" : "tgStatus", error.message, true); }
  finally {
    tgState.secretBusy = false;
    tg$("tgIssueToken").disabled = false; tg$("tgRevokeToken").disabled = false;
    tg$("tgMqttCredentials").disabled = !tgState.mqtt?.enabled;
    tg$("tgMqttRevoke").disabled = false;
  }
}

async function tgCopySecret(kind) {
  const mqtt = kind === "mqtt";
  const input = tg$(mqtt ? "tgMqttPassword" : "tgTokenValue");
  if (!input.value) return;
  try {
    await navigator.clipboard.writeText(input.value);
    tgNotice(mqtt ? "tgMqttStatus" : "tgStatus", "Скопійовано. Збережіть у безпечному місці.");
  } catch {
    input.focus(); input.select();
    tgNotice(mqtt ? "tgMqttStatus" : "tgStatus", "Автокопіювання недоступне. Скопіюйте виділене значення вручну.");
  }
}

async function tgBoot() {
  tg$("tgApiEndpoint").addEventListener("change", () => tgSelectApiEndpoint(tg$("tgApiEndpoint").value, true));
  tg$("tgApiToken").addEventListener("input", () => {
    tgState.apiTokenEdited = Boolean(tg$("tgApiToken").value.trim());
    tgUpdateApiPreview();
  });
  tg$("tgApiPath").addEventListener("input", () => {
    tgState.apiPathEdited = true;
    tgUpdateApiPreview();
  });
  tg$("tgApiBody").addEventListener("input", () => {
    tgState.apiBodyEdited = true;
    tgUpdateApiPreview();
  });
  tg$("tgApiRun").addEventListener("click", tgRunApi);
  tg$("tgCopyApiExample").addEventListener("click", tgCopyApiExample);
  tgRenderApiDocs();
  enhanceCombobox(tg$("tgApiEndpoint"));
  const app = window.Telegram?.WebApp;
  if (!app?.initData) {
    tgNotice("tgStatus", "Вхід доступний через меню бота у Telegram.");
    tg$("tgOutside").hidden = false;
    return;
  }
  app.ready(); app.expand();
  if (app.colorScheme === "dark" || app.colorScheme === "light") document.documentElement.dataset.theme = app.colorScheme;
  app.onEvent?.("themeChanged", () => { document.documentElement.dataset.theme = app.colorScheme; });
  tg$("tgReload").addEventListener("click", tgRefresh);
  tg$("tgSource").addEventListener("change", tgLoadSettlements);
  tg$("tgSettlement").addEventListener("change", tgLoadStreets);
  tg$("tgStreet").addEventListener("change", tgLoadBuildings);
  tg$("tgBuilding").addEventListener("change", tgUpdateAdd);
  tg$("tgAddressForm").addEventListener("submit", tgAddAddress);
  tg$("tgIssueToken").addEventListener("click", () => tgSecretAction("token"));
  tg$("tgRevokeToken").addEventListener("click", () => tgSecretAction("token", true));
  tg$("tgMqttCredentials").addEventListener("click", () => tgSecretAction("mqtt"));
  tg$("tgMqttRevoke").addEventListener("click", () => tgSecretAction("mqtt", true));
  tg$("tgCopyToken").addEventListener("click", () => tgCopySecret("token"));
  tg$("tgCopyMqtt").addEventListener("click", () => tgCopySecret("mqtt"));
  tg$("tgHideToken").addEventListener("click", () => tgClearSecret("token"));
  tg$("tgHideMqtt").addEventListener("click", () => tgClearSecret("mqtt"));
  document.addEventListener("visibilitychange", () => { if (document.hidden) { tgClearSecret("token"); tgClearSecret("mqtt"); } });
  try {
    const result = await tgRequest("/api/client/auth/telegram", { method: "POST", body: JSON.stringify({ init_data: app.initData }) });
    if (!result?.session_token || !result.user) throw new Error("Сервер не підтвердив вхід. Спробуйте відкрити застосунок знову.");
    tgState.session = result.session_token; tgState.user = result.user;
    tg$("tgWorkspace").hidden = false; tgRenderUser(); tgNotice("tgStatus", "Завантаження адрес…");
    await tgLoadSources(); await tgRefresh();
    for (const id of ["tgSource", "tgSettlement", "tgStreet", "tgBuilding", "tgApiEndpoint"]) enhanceCombobox(tg$(id));
  } catch (error) { tgNotice("tgStatus", error.message, true); }
}

document.addEventListener("DOMContentLoaded", tgBoot);
