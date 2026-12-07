/* Сторінка YASNо: авторизація MSAL B2C, підписки на адреси та outage-push.
   Спільні функції (екранування, час, тема, вхід адмінки) — у common.js. */
"use strict";

const yaState = {
  authorized: false,
  enabled: false,
  topPushId: 0,
  stream: null,
  streamTimer: null,
  streamLost: false,
  adminSessionEnded: false,
  submitting: false,
  region: null,
  dso: null,
  regions: [],
  regionsLoading: false,
  regionsLoaded: false,
  regionsRequestId: 0,
  city: null,
  street: null,
  house: null,
  cityRequestId: 0,
  streetRequestId: 0,
  houseRequestId: 0,
  pushes: [],
  outages: [],
  notifications: null,
  notificationsSaving: false,
  subsRequestId: 0,
  outagesRequestId: 0,
  pushesRequestId: 0,
};

const ya$ = (id) => document.getElementById(id);
const YA_STATE_KEY = "ya_auth_state";

/* Як і на клієнтній сторінці: з сервера — той самий origin. */
const yaBase = (() => {
  if (location.protocol !== "file:") return location.origin;
  let saved;
  try { saved = localStorage.getItem("dtek_api"); } catch { /* Сховище недоступне. */ }
  return (new URLSearchParams(location.search).get("api") || saved || "http://127.0.0.1:8000").replace(/\/$/, "");
})();

function yaEscapeHTML(value) {
  return String(value ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

/* ---------- запити до API ---------- */

async function yaAPI(path, options = {}) {
  const response = await fetch(yaBase + path, {
    ...options,
    headers: { Accept: "application/json", ...(options.body ? { "Content-Type": "application/json" } : {}) },
  });
  let data = null;
  try { data = await response.json(); } catch { /* Відповідь не JSON. */ }
  if (isAdminAuthError(response)) {
    yaState.adminSessionEnded = true;
    yaStopStream();
    redirectToAdminLogin();
  }
  if (!response.ok) {
    const detail = data?.detail;
    const message = typeof detail === "string" ? detail
      : typeof detail?.message === "string" ? detail.message : `HTTP ${response.status}`;
    const error = new Error(message);
    error.status = response.status;
    throw error;
  }
  return data ?? {};
}

function yaToast(message, isError = false) {
  const box = ya$("toast");
  box.hidden = false;
  box.textContent = message;
  box.className = isError ? "toast is-error" : "toast";
  clearTimeout(yaToast.timer);
  yaToast.timer = setTimeout(() => { box.hidden = true; }, isError ? 6000 : 3500);
}

function yaNotice(id, text, error = false) {
  const box = ya$(id);
  const value = text || "";
  if (box.hidden !== !value) box.hidden = !value;
  if (box.textContent !== value) box.textContent = value;
  box.classList.toggle("is-error", error);
}

/* ---------- чисті перетворення ---------- */

const YA_KIND = {
  blackout: { label: "відключення", cls: "ya-kind--blackout" },
  outage: { label: "відключення", cls: "ya-kind--blackout" },
  schedule: { label: "графік", cls: "ya-kind--schedule" },
  other: { label: "сповіщення", cls: "ya-kind--other" },
};

function yaKindMeta(kind) {
  return Object.hasOwn(YA_KIND, kind) ? YA_KIND[kind] : YA_KIND.other;
}

function yaSubTitle(sub) {
  const obj = sub.payload || sub;
  const street = yaItemLabel(obj.streetName ?? obj.street);
  const house = yaItemLabel(obj.houseNumber ?? obj.house);
  return String(
    sub.label || obj.title || obj.fullName || obj.name ||
    (street ? `${street}, ${house || "?"}` : "") ||
    (obj.address || "") ||
    `Адреса #${sub.id}`
  );
}

function yaSubMeta(sub) {
  const obj = sub.payload || sub;
  const parts = [];
  if (obj.regionName || obj.region) parts.push(yaItemLabel(obj.regionName ?? obj.region));
  if (obj.cityName || obj.city) parts.push(yaItemLabel(obj.cityName ?? obj.city));
  if (sub.label && (obj.streetName || obj.street)) {
    parts.push(`${yaItemLabel(obj.streetName ?? obj.street)}, ${yaItemLabel(obj.houseNumber ?? obj.house) || "?"}`);
  }
  return parts.length ? parts.join(" · ") : `#${obj.id || sub.id}`;
}

function yaSubHTML(sub) {
  const id = sub.id ?? sub.addressId;
  return `<li class="ya-sub" data-sub-id="${yaEscapeHTML(id)}">` +
    `<span class="ya-sub__title">${yaEscapeHTML(yaSubTitle(sub))}</span>` +
    `<span class="ya-sub__meta">${yaEscapeHTML(yaSubMeta(sub))}</span>` +
    `<div class="ya-sub__actions"><button type="button" class="ya-sub__remove" data-sub-id="${yaEscapeHTML(id)}">Видалити</button></div></li>`;
}

function yaPushHTML(push) {
  const inferred = push.outage_inferred === true || push.data?.outageInference?.inferred === true;
  const kind = inferred ? { label: "можливе відключення", cls: "ya-kind--schedule" } : yaKindMeta(push.kind || "other");
  const title = push.title || push.body || "Сповіщення";
  let body = "";
  if (push.body && push.body !== title) body = yaEscapeHTML(push.body);
  let accountHtml = "";
  const account = push.account_id || push.account_region;
  if (account) accountHtml = `<span class="ya-push__meta">${yaEscapeHTML(String(account))}</span>`;
  const detailsHtml = push.data
    ? `<details><summary>Деталі</summary><pre>${yaEscapeHTML(JSON.stringify(push.data, null, 2))}</pre></details>`
    : "";
  return `<li class="ya-push">` +
    `<div class="ya-push__head">` +
    `<span class="ya-kind ${kind.cls}">${kind.label}</span>` +
    `<span class="ya-push__title">${yaEscapeHTML(title)}</span>` +
    `<span class="ya-push__time">${fmtAgo(push.received_at) || ""}</span>` +
    `</div>` +
    (body ? `<p class="ya-push__text">${body}</p>` : "") +
    `${accountHtml}${detailsHtml}` +
    `</li>`;
}

/* ---------- авторизація (MSAL B2C redirect flow) ---------- */

function yaSetPill(el, cls, text) {
  el.className = "ya-pill " + (cls || "");
  el.textContent = text || "";
}

async function yaLoadStatus(connectStream = true) {
  try {
    const status = await yaAPI("/api/yasno/status");
    renderStatus(status || {}, connectStream);
    return status;
  } catch (error) {
    if (yaState.adminSessionEnded) return null;
    yaNotice("yaAuthStatus", `Стан YASNо: ${error.message}`, true);
    return null;
  }
}

function yaRenderStatusRows(status) {
  const authorized = status.authorized === true;
  yaSetPill(
    ya$("yaAuthPill"),
    authorized ? "is-ok" : (status.enabled !== false ? "" : "is-error"),
    authorized ? "вхід" : (status.enabled === false ? "вимкнено" : "не вхід")
  );
  const rows = [
    [status.enabled !== false ? "Активне" : "Вимкнене", "Інтеграція"],
    [authorized ? "так" : "ні", "Авторизовано"],
    [status.fcm_registered !== undefined ? (status.fcm_registered ? "так" : "ні") : "—", "FCM-токен"],
  ];
  if (status.push_verified !== undefined) rows.push([status.push_verified ? "так" : "ні", "Push-пристрій підтверджено"]);
  if (status.last_error) rows.push([status.last_error, "Остання помилка"]);
  ya$("yaStatus").innerHTML = rows.map(([v, k]) =>
    `<dt>${yaEscapeHTML(k)}</dt><dd>${yaEscapeHTML(v)}</dd>`
  ).join("");
  yaState.statusHTML = ya$("yaStatus").innerHTML;
}

function renderStatus(status, connectStream = true) {
  yaState.authorized = status.authorized === true;
  yaState.enabled = status.enabled !== false;
  yaRenderStatusRows(status);
  ya$("yaAuthForm").hidden = yaState.authorized;
  ya$("yaLoginRow").hidden = yaState.authorized;
  ya$("yaLogoutRow").hidden = !yaState.authorized;
  ya$("yaSearchCard").hidden = !yaState.authorized;
  ya$("yaSubsSection").hidden = !yaState.authorized;
  ya$("yaOutagesSection").hidden = !yaState.authorized;
  ya$("yaNotifications").hidden = !yaState.authorized;
  yaLoadPushes();
  if (!yaState.enabled || yaState.adminSessionEnded) {
    yaStopStream();
    yaSetLive("", "інтеграцію вимкнено");
  } else if (connectStream && !yaState.stream && yaState.streamTimer == null) {
    yaConnectStream();
  }
  if (yaState.authorized) {
    if (!yaState.regionsLoaded && !yaState.regionsLoading) yaLoadRegions();
    yaLoadSubs();
    yaLoadOutages();
    yaLoadNotifications();
  } else {
    yaState.subsRequestId++;
    yaState.outagesRequestId++;
    yaState.outages = [];
    yaState.notifications = null;
    yaState.regionsRequestId++;
    yaState.regionsLoading = false;
    yaState.regionsLoaded = false;
    yaState.regions = [];
    yaState.region = null;
    yaState.dso = null;
    yaFillSelect(ya$("yaRegion"), [], () => {});
    yaFillSelect(ya$("yaDso"), [], () => {});
    yaClearSearch();
    ya$("yaSubsList").innerHTML = "";
    yaRenderPushes();
    yaRenderOutages();
    ya$("yaSubsEmpty").hidden = false;
  }
}

async function yaLogin() {
  if (yaState.submitting) return;
  yaState.submitting = true;
  yaSetPill(ya$("yaAuthPill"), "", "вхід...");
  try {
    const data = await yaAPI("/api/yasno/auth/init", { method: "POST" });
    const authUrl = data?.auth_url;
    const state = data?.state;
    if (!authUrl) throw new Error("Не відкрито вхід");
    try { sessionStorage.setItem(YA_STATE_KEY, String(state ?? "")); } catch { }
    yaNotice("yaAuthStatus", "Відкриваю вхід YASNо...");
    location.href = authUrl;
  } catch (error) {
    yaToast(error.message || "Помилка входу", true);
  } finally {
    yaState.submitting = false;
  }
}

async function yaLogout() {
  if (yaState.submitting) return;
  yaState.submitting = true;
  try {
    await yaAPI("/api/yasno/logout", { method: "POST" });
    yaToast("Вийшли з акаунта YASNо");
    await yaLoadStatus();
  } catch (error) {
    yaToast("Вихід: " + (error.message || "помилка"), true);
  } finally {
    yaState.submitting = false;
  }
}

function yaAdminLogout() {
  if (ya$("adminLogout").disabled) return;
  yaStopStream();
  return adminLogout((message) => { yaToast(message, true); yaConnectStream(); });
}

/* ---------- обробник callback (B2C повертає code/state у URL) ---------- */

async function yaHandleCallbackFromUrl() {
  const params = new URLSearchParams(location.search);
  const code = params.get("code");
  const state = params.get("state");
  if (!code || !state) return false;
  const clean = new URLSearchParams(location.search);
  clean.delete("code");
  clean.delete("state");
  const cleanText = clean.toString();
  history.replaceState(null, "", location.pathname + (cleanText ? "?" + cleanText : "") + (location.hash || ""));
  try { sessionStorage.removeItem(YA_STATE_KEY); } catch { }
  try {
    const qs = new URLSearchParams({ code, state }).toString();
    await yaAPI("/api/yasno/auth/callback?" + qs, { method: "POST" });
    yaToast("Успішно ввійшли до YASNо");
  } catch (error) {
    if (!yaState.adminSessionEnded) yaNotice("yaAuthStatus", `Вхід завершився з помилкою: ${error.message}`, true);
  }
  return true;
}

/* ---------- пошук адрес ---------- */

function yaItems(data, ...keys) {
  if (Array.isArray(data)) return data;
  for (const key of [...keys, "items", "results", "data"]) {
    if (Array.isArray(data?.[key])) return data[key];
  }
  return [];
}

function yaItemId(item, entity) {
  return item?.id ?? item?.[`${entity}Id`] ?? (typeof item?.value === "number" ? item.value : undefined) ?? item;
}

function yaItemLabel(item) {
  if (item == null) return "";
  if (typeof item !== "object") return String(item);
  return String(item.title || item.fullName || item.name || item.cityName || item.streetName || item.houseNumber ||
    item.city || item.street || item.house || item.text || item.value || item.id || "");
}

async function yaLoadRegions() {
  const reqId = ++yaState.regionsRequestId;
  yaState.regionsLoading = true;
  try {
    const data = await yaAPI("/api/yasno/regions");
    if (!yaState.authorized || reqId !== yaState.regionsRequestId) return;
    yaState.regions = yaItems(data, "regions");
    yaState.regionsLoaded = true;
    yaFillSelect(ya$("yaRegion"), yaState.regions, yaOnRegionChosen, "region");
    yaNotice("yaSearchStatus", yaState.regions.length ? "Оберіть регіон та оператора мережі" : "Регіонів не знайдено");
  } catch (error) {
    if (reqId === yaState.regionsRequestId) yaNotice("yaSearchStatus", "Регіони: " + error.message, true);
  } finally {
    if (reqId === yaState.regionsRequestId) yaState.regionsLoading = false;
  }
}

function yaOnRegionChosen(sel) {
  yaState.region = yaState.regions.find((item) => String(yaItemId(item, "region")) === sel.value) || null;
  yaState.dso = null;
  yaClearSearch();
  const dsos = yaItems(yaState.region?.dsos ?? yaState.region?.operators ?? yaState.region?.dso, "dsos");
  yaFillSelect(ya$("yaDso"), dsos, (select) => yaOnDsoChosen(select, dsos), "dso");
  ya$("yaRegion").hidden = false;
  ya$("yaDso").hidden = false;
  yaNotice("yaSearchStatus", yaState.region ? "Оберіть оператора мережі" : "Оберіть регіон");
}

function yaOnDsoChosen(sel, items) {
  yaState.dso = items.find((item) => String(yaItemId(item, "dso")) === sel.value) || null;
  yaClearSearch();
  yaNotice("yaSearchStatus", yaState.dso ? "Натисніть Enter для списку міст або введіть назву" : "Оберіть оператора мережі");
}

function yaAddressParams(q, extra = {}) {
  const params = new URLSearchParams({
    region_id: String(yaItemId(yaState.region, "region")),
    dso_id: String(yaItemId(yaState.dso, "dso")),
    ...extra,
  });
  if (q) params.set("q", q);
  return params.toString();
}

function yaFillSelect(selectEl, items, onSelect, entity) {
  selectEl.innerHTML = "";
  if (!items || !Array.isArray(items) || !items.length) {
    selectEl.hidden = true;
    selectEl.disabled = true;
    return;
  }
  const placeholder = document.createElement("option");
  placeholder.value = "";
  placeholder.textContent = "Оберіть…";
  selectEl.appendChild(placeholder);
  items.forEach((item) => {
    const opt = document.createElement("option");
    const val = yaItemId(item, entity);
    opt.value = String(val);
    opt.textContent = yaItemLabel(item);
    selectEl.appendChild(opt);
  });
  selectEl.hidden = false;
  selectEl.disabled = false;
  selectEl.value = "";
  selectEl.onchange = () => onSelect(selectEl);
}

function yaClearSearch() {
  yaState.cityRequestId++;
  yaState.streetRequestId++;
  yaState.houseRequestId++;
  const cityEl = ya$("yaCity");
  const streetEl = ya$("yaStreet");
  const houseEl = ya$("yaHouse");
  cityEl.innerHTML = "";
  cityEl.hidden = true;
  cityEl.disabled = true;
  streetEl.innerHTML = "";
  streetEl.hidden = true;
  streetEl.disabled = true;
  houseEl.innerHTML = "";
  houseEl.hidden = true;
  ya$("yaStreetQuery").disabled = true;
  ya$("yaHouseQuery").disabled = true;
  ya$("yaHouse").disabled = true;
  ya$("yaAdd").disabled = true;
  yaState.city = null;
  yaState.street = null;
  yaState.house = null;
  ya$("yaCityQuery").disabled = !(yaState.region && yaState.dso);
  ya$("yaCityQuery").value = "";
  ya$("yaStreetQuery").value = "";
  ya$("yaHouseQuery").value = "";
  yaNotice("yaSearchStatus", "");
}

async function yaSearchCities(q) {
  yaState.city = null;
  yaClearSelectsOnly();
  yaFillSelect(ya$("yaCity"), [], () => {});
  yaState.cityRequestId++;
  const reqId = yaState.cityRequestId;
  const qv = String(q || "").trim();
  if (!yaState.region || !yaState.dso) {
    yaNotice("yaSearchStatus", "Оберіть регіон та оператора мережі");
    return;
  }
  yaNotice("yaSearchStatus", "Пошук міст...");
  try {
    const data = await yaAPI("/api/yasno/cities?" + yaAddressParams(qv));
    if (yaState.cityRequestId !== reqId) return;
    const items = yaItems(data, "cities");
    yaFillSelect(ya$("yaCity"), items, (sel) => yaOnCityChosen(sel, items), "city");
    yaNotice("yaSearchStatus", items.length ? "Оберіть місто" : "У довіднику відключень немає міст для цього регіону та оператора або запиту");
  } catch (error) {
    if (yaState.cityRequestId !== reqId) return;
    yaNotice("yaSearchStatus", "Пошук: " + error.message, true);
  }
}

function yaOnCityChosen(sel, items) {
  const val = sel.value;
  yaClearSelectsOnly();
  const item = items.find((it) => String(yaItemId(it, "city")) === val);
  if (!val || !item) { yaState.city = null; yaSetStep(1); return; }
  yaState.city = item;
  ya$("yaStreetQuery").disabled = false;
  yaSetStep(2);
  yaSetStep(1, "ok");
  ya$("yaStreetQuery").placeholder = "Введіть назву вулиці";
  yaNotice("yaSearchStatus", "Оберіть вулицю у " + yaItemLabel(item));
}

async function yaSearchStreets(q) {
  yaState.street = null;
  yaClearHouses();
  yaState.streetRequestId++;
  const reqId = yaState.streetRequestId;
  const city = yaState.city;
  if (!yaState.region || !yaState.dso || !city) { yaSetStep(1); return; }
  const qv = String(q || "").trim();
  yaFillSelect(ya$("yaStreet"), [], () => {});
  yaNotice("yaSearchStatus", "Пошук вулиць...");
  try {
    const data = await yaAPI("/api/yasno/streets?" + yaAddressParams(qv, { city_id: String(yaItemId(city, "city")) }));
    if (yaState.streetRequestId !== reqId) return;
    const items = yaItems(data, "streets");
    yaFillSelect(ya$("yaStreet"), items, (sel) => yaOnStreetChosen(items, sel), "street");
    yaNotice("yaSearchStatus", items.length ? "Оберіть вулицю" : "Вулиць не знайдено");
  } catch (error) {
    if (yaState.streetRequestId === reqId) yaNotice("yaSearchStatus", "Пошук: " + error.message, true);
  }
}

function yaOnStreetChosen(items, sel) {
  const val = sel ? sel.value : "";
  yaClearHouses();
  yaState.street = items?.find((it) => String(yaItemId(it, "street")) === val) || null;
  if (!val || !yaState.street) { yaSetStep(2); return; }
  ya$("yaHouseQuery").disabled = false;
  yaSetStep(3);
  yaSetStep(2, "ok");
  ya$("yaHouseQuery").placeholder = "Введіть номер будинку";
  yaNotice("yaSearchStatus", "Оберіть будинок у " + yaItemLabel(yaState.street));
}

async function yaSearchHouses(q) {
  yaState.house = null;
  yaSetAddEnabled();
  yaState.houseRequestId++;
  const reqId = yaState.houseRequestId;
  const street = yaState.street;
  if (!yaState.region || !yaState.dso || !yaState.city || !street) { yaSetStep(2); return; }
  const qv = String(q || "").trim();
  yaNotice("yaSearchStatus", qv ? "Пошук будинків..." : "");
  yaFillSelect(ya$("yaHouse"), [], () => {});
  try {
    const data = await yaAPI("/api/yasno/houses?" + yaAddressParams(qv, {
      city_id: String(yaItemId(yaState.city, "city")), street_id: String(yaItemId(street, "street")),
    }));
    if (yaState.houseRequestId !== reqId) return;
    const items = yaItems(data, "houses");
    yaFillSelect(ya$("yaHouse"), items, (sel) => yaOnHouseChosen(items, sel), "house");
    yaNotice("yaSearchStatus", items.length ? "Оберіть будинок" : "Будинків не знайдено");
  } catch (error) {
    if (yaState.houseRequestId === reqId) yaNotice("yaSearchStatus", "Пошук: " + error.message, true);
  }
}

function yaOnHouseChosen(items, sel) {
  const val = sel ? sel.value : "";
  yaState.house = items?.find((it) => String(yaItemId(it, "house")) === val) || null;
  yaSetAddEnabled();
  if (!val || !yaState.house) { yaSetStep(3); return; }
  yaSetStep(4, "ok");
  yaSetAddEnabled();
  yaNotice("yaSearchStatus", "Додайте підписку");
}

function yaSetAddEnabled() {
  ya$("yaAdd").disabled = yaState.submitting || !(yaState.region && yaState.dso && yaState.city && yaState.street && yaState.house);
}

function yaSetStep(step, state) {
  // Просте маркування: активні кроки виділяються через :has в CSS.
  // Тут лише зберігаємо стан для доступності.
  yaState.step = step;
  if (state) {
    const el = ya$("yaSearchCard");
    el.classList.remove("is-step", "is-step-" + step);
  }
}

async function yaAddSubscription() {
  if (yaState.submitting || !yaState.region || !yaState.dso || !yaState.city || !yaState.street || !yaState.house) return;
  yaState.submitting = true;
  yaSetAddEnabled();
  const label = String(ya$("yaLabel").value || "").trim().slice(0, 120);
  const city = yaState.city;
  const street = yaState.street;
  const house = yaState.house;
  try {
    const body = {
      region_id: Number(yaItemId(yaState.region, "region")),
      dso_id: Number(yaItemId(yaState.dso, "dso")),
      city_id: Number(yaItemId(city, "city")),
      street_id: Number(yaItemId(street, "street")),
      house_id: Number(yaItemId(house, "house")),
      label: label,
    };
    if ([body.region_id, body.dso_id, body.city_id, body.street_id, body.house_id].some((id) => !Number.isSafeInteger(id))) {
      throw new Error("Адреса не містить коректних ID довідника відключень");
    }
    await yaAPI("/api/yasno/addresses", { method: "POST", body: JSON.stringify(body) });
    yaToast("Адресу додано до моніторингу");
    yaClearSearch();
    ya$("yaLabel").value = "";
    await Promise.all([yaLoadSubs(), yaLoadOutages()]);
  } catch (error) {
    yaToast("Додавання: " + (error.message || "помилка"), true);
    yaNotice("yaSearchStatus", "Додавання: " + (error.message || "помилка"), true);
  } finally {
    yaState.submitting = false;
    yaSetAddEnabled();
  }
}

/* ---------- підписки ---------- */

async function yaLoadSubs() {
  if (!yaState.authorized) return;
  const reqId = ++yaState.subsRequestId;
  try {
    const data = await yaAPI("/api/yasno/addresses");
    if (!yaState.authorized || yaState.subsRequestId !== reqId) return;
    const items = yaItems(data, "addresses", "objects");
    const list = ya$("yaSubsList");
    if (!Array.isArray(items) || !items.length) {
      list.innerHTML = "";
      ya$("yaSubsEmpty").hidden = false;
      yaSetSubsCount(0);
      return;
    }
    list.innerHTML = items.map(yaSubHTML).join("");
    ya$("yaSubsEmpty").hidden = true;
    yaSetSubsCount(items.length);
  } catch (error) {
    if (!yaState.authorized || yaState.subsRequestId !== reqId) return;
    yaNotice("yaSearchStatus", "Адреси: " + error.message, true);
  }
}

function yaSetSubsCount(n) {
  // Підписки не змінюють заголовок; лише оновлюємо список.
  void n;
}

async function yaRemoveSub(row) {
  if (yaState.submitting) return;
  const id = row?.querySelector(".ya-sub__remove")?.dataset["sub-id"];
  if (!id) return;
  yaState.submitting = true;
  yaSetAddEnabled();
  row.classList.add("is-pending");
  yaNotice("yaSearchStatus", "Видалення...");
  try {
    await yaAPI(`/api/yasno/addresses/${encodeURIComponent(id)}`, { method: "DELETE" });
    yaToast("Адресу видалено");
    yaNotice("yaSearchStatus", "");
    await Promise.all([yaLoadSubs(), yaLoadOutages()]);
  } catch (error) {
    yaToast("Видалення: " + (error.message || "помилка"), true);
    yaNotice("yaSearchStatus", "Видалення: " + error.message, true);
  } finally {
    row.classList.remove("is-pending");
    yaState.submitting = false;
    yaSetAddEnabled();
  }
}

function yaRenderNotifications() {
  const settings = yaState.notifications;
  ya$("yaNotifyEnabled").checked = settings?.enabled === true;
  ya$("yaNotifyAtNight").checked = settings?.at_night === true;
  ya$("yaNotifyEnabled").disabled = !settings || yaState.notificationsSaving;
  ya$("yaNotifyAtNight").disabled = !settings || yaState.notificationsSaving;
}

async function yaLoadNotifications() {
  yaRenderNotifications();
  try {
    const settings = await yaAPI("/api/yasno/notifications");
    if (!yaState.authorized || yaState.notificationsSaving) return;
    yaState.notifications = settings;
    yaRenderNotifications();
    yaNotice("yaNotificationsStatus", "");
  } catch (error) {
    if (yaState.authorized) yaNotice("yaNotificationsStatus", "Налаштування: " + error.message, true);
  }
}

async function yaSaveNotifications() {
  if (!yaState.notifications || yaState.notificationsSaving) return;
  const previous = yaState.notifications;
  const settings = {
    enabled: ya$("yaNotifyEnabled").checked,
    at_night: ya$("yaNotifyAtNight").checked,
  };
  yaState.notifications = settings;
  yaState.notificationsSaving = true;
  yaRenderNotifications();
  try {
    await yaAPI("/api/yasno/notifications", { method: "PUT", body: JSON.stringify(settings) });
    yaToast("Налаштування оновлено");
    yaNotice("yaNotificationsStatus", "");
  } catch (error) {
    yaState.notifications = previous;
    yaNotice("yaNotificationsStatus", "Налаштування: " + error.message, true);
  } finally {
    yaState.notificationsSaving = false;
    yaRenderNotifications();
  }
}

/* ---------- відключення ---------- */

async function yaLoadOutages() {
  if (!yaState.authorized) return;
  const reqId = ++yaState.outagesRequestId;
  yaNotice("yaOutagesStatus", "Завантаження відключень...");
  try {
    // Отримує всі обрані адреси та їх відключення.
    const data = await yaAPI("/api/yasno/addresses");
    if (!yaState.authorized || yaState.outagesRequestId !== reqId) return;
    const items = yaItems(data, "addresses", "objects");
    const outages = [];
    const errors = [];
    for (const item of items) {
      const id = item?.id ?? item?.addressId;
      if (!id) continue;
      try {
        const plans = await yaAPI(`/api/yasno/addresses/${encodeURIComponent(id)}/planned-outages`);
        const address = { address_id: id, address_title: yaSubTitle(item), kind: "planned" };
        for (const key of ["today", "tomorrow"]) {
          const day = plans?.[key];
          if (!day || typeof day !== "object") continue;
          const slots = yaItems(day, "slots");
          const meta = { ...address, date: day.date, day_status: day.status, updated_on: plans.updatedOn };
          if (slots.length) slots.forEach((slot) => outages.push({ ...slot, ...meta }));
          else outages.push({ ...meta, schedule_empty: true });
        }
        if (!plans?.today && !plans?.tomorrow) {
          yaItems(plans, "plans", "outages").forEach((p) => outages.push({ ...p, ...address }));
        }
      } catch (error) { errors.push(error.message); }
      if (!yaState.authorized || yaState.outagesRequestId !== reqId) return;
    }
    try {
      const current = await yaAPI("/api/yasno/current-slots");
      yaItems(current, "slots").forEach((slot) => {
        const id = slot.address_id ?? slot.addressId ?? slot.address?.id;
        const address = items.find((item) => String(item.id ?? item.addressId) === String(id));
        outages.push({ ...slot, address_id: id, address_title: address ? yaSubTitle(address) : "", kind: "current" });
      });
    } catch (error) { errors.push(error.message); }
    if (!yaState.authorized || yaState.outagesRequestId !== reqId) return;
    yaState.outages = outages;
    yaRenderOutages();
    yaNotice("yaOutagesStatus", errors.length ? "Не всі відключення завантажено: " + errors.join("; ") : "", errors.length > 0);
  } catch (error) {
    if (!yaState.authorized || yaState.outagesRequestId !== reqId) return;
    yaNotice("yaOutagesStatus", "Відключення: " + error.message, true);
  }
}

function yaOutageTime(value) {
  if (/^\d{4}-\d{2}-\d{2}$/.test(String(value))) return fmtDayMonth(value);
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toLocaleString("uk-UA", { timeZone: "Europe/Kyiv", day: "numeric", month: "long", hour: "2-digit", minute: "2-digit" });
}

function yaSlotClock(minutes) {
  if (typeof minutes !== "number" || !Number.isFinite(minutes) || minutes < 0 || minutes > 1440) return "—";
  const rounded = Math.round(minutes);
  return `${String(Math.floor(rounded / 60)).padStart(2, "0")}:${String(rounded % 60).padStart(2, "0")}`;
}

function yaSlotRange(slot) {
  if (slot.start === 1440 && slot.state === "Off") return "00:00–24:00";
  return `${yaSlotClock(slot.start)}–${yaSlotClock(slot.end)}`;
}

const YA_SLOT_STATES = {
  On: { label: "Світло є", cls: "ya-outage--on" },
  Off: { label: "Світла немає", cls: "ya-outage--off" },
  Possible: { label: "Можливе відключення", cls: "ya-outage--possible" },
};

function yaRenderOutages() {
  const list = ya$("yaOutagesList");
  list.innerHTML = yaState.outages.map((o) => {
    const isSlot = typeof o.start === "number" || typeof o.end === "number" || typeof o.state === "string";
    const slotState = Object.hasOwn(YA_SLOT_STATES, o.state) ? YA_SLOT_STATES[o.state] : { label: "Стан невідомий", cls: "" };
    const time = o.start ?? o.time ?? o.scheduled_at;
    const metaParts = [
      (o.address_title || (o.address_id ? `Адреса #${o.address_id}` : "")),
      (o.date ? yaOutageTime(o.date) : ""),
      (isSlot ? yaSlotRange(o) : time ? `Початок: ${yaOutageTime(time)}` : ""),
      (!isSlot && o.end ? `Кінець: ${yaOutageTime(o.end)}` : ""),
      (o.duration ? `Тривалість: ${o.duration}` : ""),
      (o.kind === "current" ? "Актуальне" : "Заплановане"),
      (o.day_status ? `Статус графіка: ${o.day_status}` : ""),
      (o.updated_on ? `Оновлено: ${yaOutageTime(o.updated_on)}` : ""),
    ].filter(Boolean);
    const title = o.schedule_empty ? "Графік ще не отримано" : isSlot ? slotState.label : o.title || "Відключення";
    return `<li class="ya-outage ${isSlot ? slotState.cls : ""}"><span class="ya-outage__time">${yaEscapeHTML(String(title))}</span>` +
      `<span class="ya-outage__meta">${yaEscapeHTML(metaParts.join(" · ") || "Заплановано")}</span></li>`;
  }).join("");
  list.hidden = !yaState.outages.length;
  ya$("yaOutagesEmpty").hidden = yaState.outages.length > 0;
}

/* ---------- push-стрічка ---------- */

function yaMergePushes(pushes) {
  const byId = new Map(yaState.pushes.map((push) => [Number(push.id), push]));
  for (const push of pushes) {
    const id = Number(push.id);
    if (Number.isSafeInteger(id) && id > 0) byId.set(id, push);
  }
  yaState.pushes = [...byId.values()].sort((a, b) => Number(b.id) - Number(a.id)).slice(0, 50);
  yaState.topPushId = yaState.pushes.reduce((max, push) => Math.max(max, Number(push.id)), yaState.topPushId);
}

function yaRenderPushes() {
  ya$("yaPushesEmpty").hidden = yaState.pushes.length > 0;
  ya$("yaPushes").innerHTML = yaState.pushes.map(yaPushHTML).join("");
}

async function yaLoadPushes() {
  if (yaState.adminSessionEnded) return;
  const reqId = ++yaState.pushesRequestId;
  try {
    const data = await yaAPI("/api/yasno/pushes?limit=50");
    if (yaState.adminSessionEnded || yaState.pushesRequestId !== reqId) return;
    yaMergePushes(data.pushes || []);
    yaRenderPushes();
  } catch (error) {
    if (yaState.adminSessionEnded || yaState.pushesRequestId !== reqId) return;
    yaNotice("yaPushesStatus", "Сповіщення: " + error.message, true);
  }
}

function yaAppendPush(push) {
  const id = Number(push?.id);
  if (!Number.isSafeInteger(id) || id <= yaState.topPushId) return false;
  yaMergePushes([push]);
  yaRenderPushes();
  ya$("yaPushes").firstElementChild?.classList.add("is-fresh");
  return true;
}

const YA_STREAM_RETRY_MIN = 5000;
const YA_STREAM_RETRY_MAX = 60000;

function yaStopStream() {
  clearTimeout(yaState.streamTimer);
  yaState.streamTimer = null;
  yaState.stream?.close?.();
  yaState.stream = null;
}

function yaSetLive(cls, text) {
  ya$("yaLive").className = "ya-live " + (cls || "");
  ya$("yaLiveText").textContent = text || "";
}

async function yaRefreshPushStatus(source) {
  try {
    const status = await yaAPI("/api/yasno/status");
    if (yaState.stream === source && !yaState.adminSessionEnded) yaRenderStatusRows(status);
  } catch (error) {
    if (yaState.stream === source && !yaState.adminSessionEnded) yaNotice("yaAuthStatus", `Стан YASNо: ${error.message}`, true);
  }
}

function yaConnectStream() {
  yaStopStream();
  if (typeof EventSource === "undefined" || !yaState.enabled || yaState.adminSessionEnded) {
    yaSetLive("", yaState.enabled ? "живий потік недоступний" : "інтеграцію вимкнено");
    return;
  }
  const source = new EventSource(`${yaBase}/api/yasno/stream`);
  yaState.stream = source;
  source.onopen = () => {
    if (yaState.stream !== source) return;
    const recovered = yaState.streamLost;
    yaState.streamLost = false;
    yaState.streamDelay = 0;
    yaSetLive("is-ok", "живий потік під'єднано");
    yaLoadPushes();
    if (recovered) yaLoadStatus();
  };
  source.onmessage = (event) => {
    if (yaState.stream !== source) return;
    try {
      const push = JSON.parse(event.data);
      if (yaAppendPush(push) && push.kind === "system_message") yaRefreshPushStatus(source);
    } catch { }
  };
  source.onerror = () => {
    if (yaState.stream !== source) return;
    yaState.streamLost = true;
    if (source.readyState !== 2) { yaSetLive("is-err", "перепід'єднання..."); return; }
    source.close();
    yaState.stream = null;
    yaStreamClosed();
  };
}

async function yaStreamClosed() {
  yaSetLive("is-err", "потік зупинено");
  await yaLoadStatus(false);
  if (yaState.adminSessionEnded || !yaState.enabled || yaState.stream || yaState.streamTimer != null) return;
  const delay = yaState.streamDelay
    ? Math.min(yaState.streamDelay * 2, YA_STREAM_RETRY_MAX)
    : YA_STREAM_RETRY_MIN;
  yaState.streamDelay = delay;
  yaSetLive("is-err", "з'єднання втрачено, повтор...");
  yaState.streamTimer = setTimeout(() => {
    if (yaState.enabled && !yaState.adminSessionEnded) yaConnectStream();
  }, delay);
}

/* ---------- DOMContentLoaded ---------- */

document.addEventListener("DOMContentLoaded", async () => {
  initThemeToggle(ya$("themeToggle"));
  ya$("adminLogout").addEventListener("click", yaAdminLogout);

  ya$("yaAuthForm").addEventListener("submit", (event) => {
    event.preventDefault();
    yaLogin();
  });
  ya$("yaLogout").addEventListener("click", yaLogout);

  ya$("yaCityQuery").addEventListener("keydown", (event) => {
    if (event.key === "Enter") { event.preventDefault(); yaSearchCities(ya$("yaCityQuery").value); }
  });
  ya$("yaCityQuery").addEventListener("input", () => {
    yaSetStep(1);
    yaState.cityRequestId++;
    yaState.city = null;
    yaFillSelect(ya$("yaCity"), [], () => {});
    yaClearSelectsOnly();
  });
  ya$("yaStreetQuery").addEventListener("input", () => {
    yaState.streetRequestId++;
    yaState.street = null;
    yaFillSelect(ya$("yaStreet"), [], () => {});
    yaClearHouses();
  });
  ya$("yaHouseQuery").addEventListener("input", () => {
    yaState.houseRequestId++;
    yaState.house = null;
    yaFillSelect(ya$("yaHouse"), [], () => {});
    yaSetAddEnabled();
  });
  ya$("yaStreetQuery").addEventListener("keydown", (event) => {
    if (event.key === "Enter") { event.preventDefault(); yaSearchStreets(ya$("yaStreetQuery").value); }
  });
  ya$("yaHouseQuery").addEventListener("keydown", (event) => {
    if (event.key === "Enter") { event.preventDefault(); yaSearchHouses(ya$("yaHouseQuery").value); }
  });

  ya$("yaSearchForm").addEventListener("submit", (event) => {
    event.preventDefault();
    if (yaState.city && yaState.street && yaState.house) yaAddSubscription();
  });

  ya$("yaNotifyEnabled").addEventListener("change", yaSaveNotifications);
  ya$("yaNotifyAtNight").addEventListener("change", yaSaveNotifications);
  ya$("yaSubsList").addEventListener("click", (event) => {
    if (event.target.matches(".ya-sub__remove")) yaRemoveSub(event.target.closest(".ya-sub"));
  });
  ya$("yaSubsReload").addEventListener("click", yaLoadSubs);
  ya$("yaOutagesReload").addEventListener("click", yaLoadOutages);

  await yaHandleCallbackFromUrl();
  if (!yaState.adminSessionEnded) await yaLoadStatus();
});

function yaClearSelectsOnly() {
  yaState.streetRequestId++;
  yaFillSelect(ya$("yaStreet"), [], () => {});
  yaState.street = null;
  ya$("yaStreetQuery").value = "";
  ya$("yaStreetQuery").disabled = true;
  yaClearHouses();
}

function yaClearHouses() {
  yaState.houseRequestId++;
  yaFillSelect(ya$("yaHouse"), [], () => {});
  yaState.house = null;
  ya$("yaHouseQuery").value = "";
  ya$("yaHouseQuery").disabled = true;
  yaSetAddEnabled();
}
