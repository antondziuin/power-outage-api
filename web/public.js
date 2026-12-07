/* Публічна сторінка: загальні графіки відключень за чергами для кожного регіону
   й постачальника. Чистий JS, без збирання; спільні функції — у common.js.
   Сторінка звертається лише до відкритих маршрутів API: каталог джерел, черги,
   графіки на сьогодні й тиждень, повідомлення постачальника. Працює тоді, коли
   її віддає сам сервіс: усі запити — на той самий origin. */
"use strict";

const $ = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];

/* Стан джерел перевіряємо раз на 30 с, поки вкладка браузера видима. */
const REFRESH_MS = 30000;
const TODAY_LEAD = "Оберіть свою чергу, щоб бачити найближчі відключення.";
const NO_DATA = "Дані ще не отримано, спробуйте пізніше";
const OFFLINE = "немає зв’язку з сервісом";
// Порожній вимкнений список, поки черг ще немає.
const EMPTY_OPTION = '<option value="">—</option>';
// Вкладки адмінки, на які вели старі посилання на цю сторінку (/#streets тощо).
const ADMIN_TABS = ["addresses", "streets", "changes", "raw"];

const state = {
  source: null,
  sources: [],
  sourcesShown: "",
  // Текст помилки останньої невдалої перевірки стану сервісу; null — зв’язок є.
  sourcesError: null,
  controller: new AbortController(),
  groups: [],
  groupNames: new Map(),
  // Вибрана черга ("" — усі) та черга з посилання ?group= для першого джерела.
  group: "",
  linkGroup: new URLSearchParams(location.search).get("group") || null,
  todayCache: null,
  messages: null,
  weekCache: new Map(),
  // Тижневий графік на екрані (ключ кешу й черга): його перемальовує годинник.
  weekShown: null,
  // Знімок, дані якого зараз на екрані: інший id у каталозі джерел — час оновитися.
  snapshotId: null,
  loading: false,
  notice: null,
  dataRequest: 0,
  weekRequest: 0,
  sourcesRequest: 0,
  minute: null,
};

function qs(params) {
  if (!params) return "";
  const clean = Object.entries(params).filter(([, value]) => value != null && value !== "");
  return clean.length ? "?" + new URLSearchParams(clean).toString() : "";
}

/* Запит до відкритого API. Дані стосуються вибраного джерела (source); каталог
   джерел запитується з source: null. Відповідь, що прийшла вже після зміни
   джерела, відкидається як AbortError — викликач мовчки завершується. */
async function getJSON(path, params = {}) {
  const controller = state.controller;
  try {
    let res;
    try {
      res = await fetch(path + qs({ source: state.source, ...params }), {
        headers: { Accept: "application/json" }, signal: controller.signal,
      });
    } catch {
      // Мережа недоступна або сервіс не відповідає.
      const error = new Error(OFFLINE);
      error.offline = true;
      throw error;
    }
    if (!res.ok) {
      let detail = "";
      try {
        const value = (await res.json()).detail;
        if (typeof value === "string") detail = value;
      } catch { /* не JSON */ }
      const error = new Error(detail || (res.status >= 500 ? "сервіс тимчасово недоступний" : `HTTP ${res.status}`));
      error.status = res.status;
      throw error;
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

/* Розмітку замінюємо лише тоді, коли вона справді змінилася: інакше браузер
   перебудовує графік і скидає його прокрутку та виділений текст. Порівнюємо
   з тим, що записали самі (браузер серіалізує DOM по-своєму), тому всі зміни
   цих елементів ідуть лише через цю функцію. true — вміст замінено. */
function paintHTML(element, html) {
  if (element._html === html) return false;
  element._html = html;
  element.innerHTML = html;
  return true;
}

function setText(element, text) {
  if (element.textContent !== text) element.textContent = text;
}

/* Екранні читачі озвучують лише зміни, які спричинив сам користувач (вибір
   черги чи джерела); щохвилинне перемальовування й фонові оновлення — мовчки.
   Позначку ставимо безпосередньо перед зміною вмісту, а не наперед. */
function setLive(element, announce) {
  const value = announce ? "polite" : "off";
  if (element.getAttribute("aria-live") !== value) element.setAttribute("aria-live", value);
}

/* paintHTML для області, яку озвучують екранні читачі. */
function paintLive(element, html, announce) {
  if (element._html === html) return false;
  setLive(element, announce);
  return paintHTML(element, html);
}

/* ---------- вкладки ---------- */

const TABS = ["today", "week"];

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
  if (location.hash.slice(1) !== tab) history.replaceState(null, "", `${location.pathname}${location.search}#${tab}`);
  if (load) LOADERS[tab]?.();
}

/* Старі посилання на вкладки адмінки (/#streets тощо) відкривають адмінку —
   з тими самими параметрами й вкладкою, без запису в історії. */
function openAdminTab() {
  if (!ADMIN_TABS.includes(location.hash.slice(1))) return false;
  replaceLocation(`admin${location.search}${location.hash}`);
  return true;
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
    if (openAdminTab()) return;
    const tab = location.hash.slice(1);
    if (!TABS.includes(tab) || tab === activeTab()) return;
    // Посилання в панелі («Сьогодні / завтра» на тижневій вкладці) ховає панель разом
    // із фокусом, і він падає на <body>: тоді фокус — на кнопку нової вкладки.
    const focused = document.activeElement;
    const panel = focused?.closest?.(".panel");
    showTab(tab, { focus: !focused || focused === document.body || (panel != null && panel.dataset.panel !== tab) });
  });
  const initial = location.hash.slice(1);
  if (TABS.includes(initial)) showTab(initial, { load: false });
}

/* Вкладку щойно відкрито: поточна година має бути видимою. */
const LOADERS = {
  today: () => renderToday({ reveal: true }),
  week: () => loadWeek({ reveal: true }),
};

/* ---------- джерела та стан у шапці ---------- */

function currentSource() {
  return state.sources.find((source) => source.id === state.source) || null;
}

/* Джерело без даних, яке ще й не оновлюється, відвідувачу нічого не покаже. */
function visibleSources(list) {
  return (Array.isArray(list) ? list : []).filter((source) => source.enabled || source.has_data);
}

/* Каталог джерел: перелік у шапці й вибір — ?source=, збережений вибір
   або типове джерело сервісу. */
function applySources(data) {
  syncClock(data.server_time);
  state.sources = visibleSources(data.sources);
  const select = $("#sourceSelect");
  // Перелік перебудовуємо лише за змін: інакше відкритий список закривався б.
  const shown = JSON.stringify(state.sources.map((source) => [source.id, source.name, source.provider, source.enabled]));
  if (shown !== state.sourcesShown) {
    state.sourcesShown = shown;
    select.innerHTML = state.sources.map((source) =>
      `<option value="${esc(source.id)}">${esc(source.name)} · ${esc(source.provider)}${source.enabled ? "" : " · не оновлюється"}</option>`
    ).join("") || '<option value="">Джерела не налаштовано</option>';
  }
  const known = (id) => state.sources.some((source) => source.id === id);
  if (!known(state.source)) {
    // Вибране джерело зникло з налаштувань сервісу — його дані більше не показуємо.
    if (state.source != null) resetData();
    const requested = new URLSearchParams(location.search).get("source") || storedValue("power_source");
    selectSource(known(requested) ? requested : known(data.default_source) ? data.default_source
      : state.sources[0]?.id ?? null);
  }
  select.value = state.source ?? "";
  select.disabled = !state.sources.length;
  updateSourceControls();
}

/* Черга нового джерела: з посилання ?group= (лише для першого джерела сторінки),
   інакше збережена для цього джерела. */
function selectSource(id) {
  state.source = id;
  state.group = (id && (state.linkGroup || storedValue(`power_group:${id}`))) || "";
  if (id) state.linkGroup = null;
}

function updateSourceControls() {
  const source = currentSource();
  const url = safeHttpURL(source?.url);
  for (const link of [$("#sourceLink"), $("#queueHelpLink")]) {
    if (url) link.href = url;
  }
  $("#sourceLink").hidden = !url;
  $("#queueHelp").hidden = !url;
  if (source) document.title = `${source.name} · Графіки відключень світла`;
  syncPageURL();
}

/* Адреса сторінки відображає вибір — джерело й чергу: нею можна поділитися,
   а перезавантаження вибору не скидає. */
function syncPageURL() {
  if (!state.source) return;
  const page = new URL(location.href);
  page.searchParams.set("source", state.source);
  if (state.group) page.searchParams.set("group", state.group);
  else page.searchParams.delete("group");
  if (page.href !== location.href) history.replaceState(null, "", page);
}

/* Годинник пристрою може розходитися з сервером: тоді відлік і «… тому»
   рахуються за часом сервісу. Розбіжність до 2 с не виправляємо. */
function syncClock(serverTime) {
  const skew = Date.parse(serverTime) - Date.now();
  clock.now = Number.isFinite(skew) && Math.abs(skew) >= 2000 ? () => new Date(Date.now() + skew) : () => new Date();
}

function fmtCountdown(secs) {
  return secs < 120 ? `${secs} с` : fmtDuration(Math.ceil(secs / 60));
}

/* Остання перевірка не вдалася, а вдалої не було понад три інтервали (або зовсім):
   графік на екрані може вже не відповідати сайту постачальника. Поодинокий збій
   між вдалими перевірками — ще не привід для тривоги. */
function isStale(source) {
  if (!source.has_error) return false;
  const checked = Date.parse(source.last_ok_at || "");
  return !Number.isFinite(checked) || clock.now() - checked > 3 * (Number(source.interval_seconds) || 0) * 1000;
}

/* Попередження над графіком: у шапці рядок стану обрізається, а червону крапку
   легко не помітити. Лише коли на екрані є дані, що могли застаріти. */
function paintStale(source) {
  const stale = source != null && state.todayCache != null && isStale(source);
  const since = source?.last_ok_at || source?.latest_snapshot?.fetched_at;
  const text = stale ? "Дані можуть бути застарілими: сервіс не може отримати оновлення від постачальника"
    + (since ? ` з ${fmtShortTime(since)}` : "") + ". Показано останній отриманий графік." : "";
  for (const box of [$("#todayStale"), $("#weekStale")]) {
    setText(box, text);
    box.hidden = !stale;
  }
}

/* Рядок стану під назвою: коли сервіс востаннє перевірив сайт постачальника
   і від якого часу графік. Перемальовується щосекунди разом із відліком. */
function paintStatus() {
  const dot = $("#liveDot");
  const sub = $("#brandSub");
  paintStale(currentSource());
  if (state.sourcesError) {
    // Показаний графік лишається на екрані до відновлення зв’язку.
    dot.className = "brand__dot is-err";
    sub.textContent = OFFLINE;
    sub.title = [
      `Не вдалося отримати стан сервісу: ${state.sourcesError}.`,
      state.todayCache ? "Показано останній отриманий графік." : "",
      "Сторінка повторить спробу автоматично.",
    ].filter(Boolean).join("\n");
    return;
  }
  const source = currentSource();
  if (!source) {
    if (state.sourcesShown) {
      dot.className = "brand__dot";
      sub.textContent = "джерела даних не налаштовано";
      sub.title = "";
    }
    return;
  }
  const latest = source.latest_snapshot;
  const stale = isStale(source);
  let text = source.last_ok_at ? `перевірено ${fmtAgo(source.last_ok_at)}`
    : latest ? `оновлено ${fmtAgo(latest.fetched_at)}` : "даних поки немає";
  if (latest?.source_update) text += ` · графік від ${fmtSourceUpdate(latest.source_update)}`;
  // Про застарілі дані каже червона крапка й попередження над графіком (paintStale).
  sub.textContent = text;
  sub.title = [
    !source.enabled ? "Автоматичне оновлення цього джерела вимкнено."
      : source.interval_seconds > 0 ? `Сервіс перевіряє сайт постачальника кожні ${fmtCountdown(Math.round(source.interval_seconds))}.` : "",
    latest?.source_update ? `«Графік від» — коли постачальник востаннє змінив графік (${latest.source_update}).` : "",
    latest ? `Дані збережено ${fmtTime(latest.fetched_at)}.` : "Сервіс ще не отримав даних від постачальника.",
    stale ? "Останні перевірки не вдалися: показано попередні дані."
      : source.has_error ? "Остання перевірка не вдалася; сервіс невдовзі повторить її." : "",
  ].filter(Boolean).join("\n");
  // Перше завантаження джерела — блимає; далі колір показує стан перевірок.
  dot.className = "brand__dot" + (state.loading && state.snapshotId == null ? " is-load"
    : !source.enabled || source.running === false ? "" : stale ? " is-err" : " is-ok");
}

/* Відлік до наступної перевірки за часом сервісу. */
function paintTick() {
  paintStatus();
  const tick = $("#tick");
  const source = currentSource();
  if (!source || state.sourcesError) {
    tick.textContent = "";
    return;
  }
  if (!source.enabled) {
    tick.textContent = "оновлення вимкнено";
    return;
  }
  if (source.running === false) {
    tick.textContent = "оновлення зупинено";
    return;
  }
  const secs = source.next_poll_at ? Math.round((new Date(source.next_poll_at) - clock.now()) / 1000) : null;
  tick.textContent = secs != null && secs > 0 ? `наступна перевірка через ${fmtCountdown(secs)}` : "перевірка…";
  // Перевірка вже йде — дізнаємося результат за кілька секунд, а не через 30.
  if ((secs == null || secs <= 0) && !paintTick.pending) {
    paintTick.pending = setTimeout(() => {
      paintTick.pending = null;
      if (document.visibilityState !== "hidden") refreshSources();
    }, 5000);
  }
}

/* Свіжий стан джерел. Новий знімок вибраного джерела — тихе оновлення даних:
   вибрані черга й день лишаються, графік на екрані не зникає. */
async function refreshSources() {
  const request = ++state.sourcesRequest;
  try {
    const data = await getJSON("/api/v1/sources", { source: null });
    if (request !== state.sourcesRequest) return;
    state.sourcesError = null;
    applySources(data);
    paintTick();
    const source = currentSource();
    if (!source) {
      showNotice("Джерела даних ще не налаштовано.");
      return;
    }
    if (state.loading) return;
    const latest = source.latest_snapshot;
    if (!latest) {
      // Перший знімок ще не отримано: запитувати графік поки марно.
      if (!state.todayCache) showNotice(`${NO_DATA}. Щойно сервіс отримає графік, сторінка оновиться сама.`);
      return;
    }
    if (latest.id === state.snapshotId) return;
    const before = state.snapshotId;
    const updated = await loadData({ silent: state.todayCache != null });
    if (updated && before != null && state.snapshotId !== before) toast("Графік оновлено");
  } catch (err) {
    if (err.name === "AbortError" || request !== state.sourcesRequest) return;
    // Уже показані дані лишаються; у шапці — «немає зв’язку» до наступної вдалої перевірки.
    state.sourcesError = err.message;
    if (!state.sources.length) $("#sourceSelect").innerHTML = '<option value="">Джерела недоступні</option>';
    if (!state.todayCache && !state.loading) {
      showNotice(`Не вдалося завантажити графік: ${err.message}. Сторінка спробує ще раз автоматично.`, "error");
    }
    paintTick();
  }
}

/* Дані попереднього джерела більше не показуються: запити скасовуються,
   кеші й фільтри очищаються. */
function resetData({ announce = false } = {}) {
  state.controller.abort();
  state.controller = new AbortController();
  state.dataRequest += 1;
  state.weekRequest += 1;
  state.loading = false;
  state.groups = [];
  state.groupNames = new Map();
  state.todayCache = null;
  state.messages = null;
  state.weekCache = new Map();
  state.weekShown = null;
  state.snapshotId = null;
  for (const selector of ["#todayGroup", "#weekGroup", "#weekDay"]) {
    paintHTML($(selector), EMPTY_OPTION);
    $(selector).disabled = true;
  }
  setText($("#todayLead"), TODAY_LEAD);
  showNotice("Завантаження графіка…", "loading", { announce });
}

async function changeSource() {
  const source = $("#sourceSelect").value;
  if (!source || source === state.source) return;
  resetData({ announce: true });
  selectSource(source);
  storeValue("power_source", source);
  updateSourceControls();
  paintTick();
  // Свіжий стан нового джерела й його графік — паралельно.
  await Promise.all([refreshSources(), loadData({ announce: true })]);
}

/* ---------- дані джерела ---------- */

/* Черга, яку обрав користувач: запам’ятовується для джерела й потрапляє в адресу. */
function chooseGroup(group) {
  state.group = group;
  storeValue(`power_group:${state.source}`, group);
  syncPageURL();
}

function groupName(code) {
  return state.groupNames.get(code) || queueLabel(code);
}

function noteHTML(text, tone = "") {
  return `<p class="empty-state${tone ? ` is-${tone}` : ""}">${esc(text)}</p>`;
}

function setTodayNote(text, tone = "", announce = false) {
  const note = $("#todayEmpty");
  const className = `empty-state${tone ? ` is-${tone}` : ""}`;
  if (note.className !== className) note.className = className;
  if (note.textContent !== text) {
    setLive(note, announce);
    note.textContent = text;
  }
  note.hidden = !text;
}

/* Пояснення замість графіка в обох вкладках: завантаження, даних немає, помилка. */
function showNotice(text, tone = "", { announce = false } = {}) {
  state.notice = { text, tone };
  setTodayNote(text, tone, announce);
  paintLive($("#todaySummary"), "", announce);
  for (const selector of ["#todayLegend", "#todayCards", "#queueState", "#weekLegend"]) paintHTML($(selector), "");
  $("#queueState").hidden = true;
  state.weekShown = null;
  paintHTML($("#weekTable"), noteHTML(text, tone));
}

/* Черги, фактичний графік і повідомлення вибраного джерела; тижневий графік —
   якщо відкрито його вкладку. silent — фонове оновлення: екран не очищується,
   вибрані черги й день лишаються. announce — завантаження почав користувач.
   Повертає true, якщо дані оновлено. */
async function loadData({ silent = false, announce = false } = {}) {
  const request = ++state.dataRequest;
  state.loading = true;
  if (!silent) showNotice("Завантаження графіка…", "loading", { announce });
  paintStatus();
  try {
    const [groups, today, messages] = await Promise.all([
      getJSON("/api/v1/groups"),
      getJSON("/api/v1/today"),
      // Повідомлення лише доповнюють картки: без них графік однаково показуємо.
      getJSON("/api/v1/messages").catch((err) => {
        if (err.name === "AbortError") throw err;
        return null;
      }),
    ]);
    if (request !== state.dataRequest) return false;
    state.notice = null;
    applyGroups(groups.groups || []);
    state.todayCache = today;
    state.messages = messages?.messages ?? null;
    state.snapshotId = today.snapshot_id ?? currentSource()?.latest_snapshot?.id ?? null;
    state.weekCache = new Map();
    syncTodayGroups();
    renderToday({ announce });
    // Тижневий графік має власний лічильник запитів: на нього не чекаємо.
    if (activeTab() === "week") loadWeek({ silent });
    return true;
  } catch (err) {
    if (err.name === "AbortError" || request !== state.dataRequest) return false;
    // Фонове оновлення не прибирає вже показаний графік.
    if (!silent || !state.todayCache) {
      showNotice(err.status === 503 ? `${NO_DATA}. Щойно сервіс отримає графік, сторінка оновиться сама.`
        : `Не вдалося завантажити графік: ${err.message}. Сторінка спробує ще раз автоматично.`,
      err.status === 503 ? "" : "error", { announce });
    }
    return false;
  } finally {
    if (request === state.dataRequest) {
      state.loading = false;
      paintStatus();
    }
  }
}

/* Перелік черг: назви для підписів і вибір черги тижневого графіка. */
function applyGroups(groups) {
  state.groups = [...groups].sort((a, b) => compareGroupCodes(a.code, b.code));
  state.groupNames = new Map(state.groups.map((group) => [group.code, group.name]));
  const known = (code) => state.groups.some((group) => group.code === code);
  const weekGroup = $("#weekGroup");
  const wanted = [state.group, weekGroup.value].find(known);
  paintHTML(weekGroup, state.groups.map((g) => `<option value="${esc(g.code)}">${esc(g.name)} · ${esc(g.code)}</option>`).join("")
    || EMPTY_OPTION);
  if (wanted) weekGroup.value = wanted;
  weekGroup.disabled = !state.groups.length;
  const weekDay = $("#weekDay");
  const day = weekDay.value;
  paintHTML(weekDay, '<option value="">усі дні</option>'
    + [1, 2, 3, 4, 5, 6, 7].map((d) => `<option value="${d}">${DAY_NAMES[d]}</option>`).join(""));
  weekDay.value = /^[1-7]$/.test(day) ? day : "";
  weekDay.disabled = !state.groups.length;
}

/* У фактичному графіку зазвичай лише частина черг, тому фільтр будуємо
   за тим, що справді опубліковано; вибрана черга зберігається. */
function syncTodayGroups() {
  const entries = todayGroupEntries(state.todayCache, state.groups);
  const select = $("#todayGroup");
  paintHTML(select, `<option value="">усі черги (${entries.length})</option>`
    + entries.map(([code, name]) => `<option value="${esc(code)}">${esc(name)} · ${esc(code)}</option>`).join(""));
  select.value = entries.some(([code]) => code === state.group) ? state.group : "";
  select.disabled = !entries.length;
}

/* Час, на який чинний стан черг. Знімок зберігається лише тоді, коли дані змінилися,
   тож його fetched_at — час останньої зміни; новіша вдала перевірка (як «перевірено
   X тому» в шапці) підтвердила той самий стан пізніше. */
function queueStateTime(fetchedAt) {
  const checked = currentSource()?.last_ok_at;
  return (Date.parse(checked || "") || 0) > (Date.parse(fetchedAt || "") || 0) ? checked : fetchedAt;
}

/* Стан черг перемальовується з кожною новою вдалою перевіркою (змінюється час):
   розгорнутий перелік «Стан усіх черг» і фокус на ньому при цьому лишаються. */
function paintQueueState(html) {
  const box = $("#queueState");
  const details = box.querySelector("details");
  const open = !!details?.open;
  const focused = !!details?.contains(document.activeElement);
  if (paintHTML(box, html)) {
    const next = box.querySelector("details");
    if (next && open) next.open = true;
    if (next && focused) next.querySelector("summary")?.focus({ preventScroll: true });
  }
  box.hidden = !html;
}

/* Дні фактичного графіка; з вибраною чергою — лише її рядки. */
function todayDays(group) {
  return Object.values(state.todayCache?.days || {})
    .map((day) => (group ? { ...day, groups: day.groups?.[group] ? { [group]: day.groups[group] } : {} } : day))
    .filter((day) => Object.keys(day.groups || {}).length);
}

/* Фактичний графік із кешу: підсумок для вибраної черги, стан черг, картки днів.
   announce — зміну спричинив користувач (озвучується); reveal — вкладку щойно
   відкрито. До поточної години прокручуємо лише нову розмітку (настав наступний
   проміжок, нові дані чи інша черга), а не щохвилини: прокрутку користувача
   годинник не перебиває. */
function renderToday({ announce = false, reveal = false } = {}) {
  const data = state.todayCache;
  if (!data) return;
  const now = kyivNow();
  const group = $("#todayGroup").value;
  const days = todayDays(group);
  renderTodaySummary(group, days, now, announce);
  paintQueueState(queueStateHTML(data.flags, queueStateTime(data.fetched_at)));
  paintHTML($("#todayLegend"), days.length ? renderLegendItems(data.time_type) : "");
  setTodayNote(days.length ? "" : group
    ? `Для черги «${groupName(group)}» фактичний графік не опубліковано.`
    : "Фактичний графік поки не опубліковано.", "", announce);
  const box = $("#todayCards");
  const html = days.map((day) => dayCardHTML(day, data.time_zone || {}, data.slot_minutes || 60, now)).join("")
    + (days.length ? tomorrowNoteHTML(Object.values(data.days || {}), state.messages) : "");
  if (paintHTML(box, html) || reveal) revealNow(box);
}

/* «Зараз і далі» для вибраної черги. */
function renderTodaySummary(group, days, now = kyivNow(), announce = false) {
  const box = $("#todaySummary");
  const lead = $("#todayLead");
  if (!group) {
    paintLive(box, "", announce);
    setText(lead, TODAY_LEAD);
    return;
  }
  setText(lead, `${groupName(group)}: найближчі відключення за графіком постачальника.`);
  const data = state.todayCache || {};
  const outlook = scheduleOutlook(days.map((day) => ({ date: day.date, hours: day.groups[group]?.hours })),
    data.time_zone || {}, data.slot_minutes || 60, now);
  // Опубліковано лише минулі дні — прямо кажемо, що на сьогодні графіка ще немає.
  paintLive(box, outlook.hasData || !days.length ? renderOutlook(outlook, now)
    : '<div class="outlook outlook--unknown"><p class="outlook__now"><span class="outlook__dot" aria-hidden="true"></span>Графік на сьогодні ще не опубліковано</p></div>', announce);
}

/* ---------- тижневий графік ---------- */

/* Тижневий шаблон вибраної черги (усі дні або один). silent — без заглушки
   «Завантаження…»: попередній графік лишається, доки не прийде новий;
   reveal — вкладку щойно відкрито. */
async function loadWeek({ silent = false, reveal = false } = {}) {
  const request = ++state.weekRequest;
  const table = $("#weekTable");
  const group = $("#weekGroup").value;
  const day = $("#weekDay").value;
  if (!group) {
    state.weekShown = null;
    paintHTML($("#weekLegend"), "");
    paintHTML(table, state.notice ? noteHTML(state.notice.text, state.notice.tone) : noteHTML("Черги ще не завантажено."));
    return;
  }
  const cache = state.weekCache;
  const key = `${group}|${day}`;
  if (!cache.has(key) && !silent) {
    state.weekShown = null;
    paintHTML($("#weekLegend"), "");
    paintHTML(table, noteHTML("Завантаження…", "loading"));
  }
  try {
    let data = cache.get(key);
    if (!data) {
      data = await getJSON("/api/v1/schedule", { group, day });
      cache.set(key, data);
    }
    if (request !== state.weekRequest) return;
    state.weekShown = { key, group };
    renderWeek(data, group, { reveal });
  } catch (err) {
    if (err.name === "AbortError" || request !== state.weekRequest) return;
    state.weekShown = null;
    paintHTML($("#weekLegend"), "");
    paintHTML(table, err.status === 503 ? noteHTML(`${NO_DATA}.`)
      : noteHTML(`Не вдалося завантажити тижневий графік: ${err.message}.`, "error"));
  }
}

function renderWeek(data, group, { reveal = false } = {}) {
  const table = $("#weekTable");
  const legend = $("#weekLegend");
  if (data.schedule_kind === "dated") {
    paintHTML(legend, "");
    paintHTML(table, '<p class="notice">Постачальник публікує графіки за датами, без тижневого шаблону. Перегляньте вкладку <a href="#today">«Сьогодні / завтра»</a>.</p>');
    return;
  }
  const entry = data.groups?.[group];
  const grid = entry ? renderScheduleGrid(weekRows(entry, kyivNow()), data.time_zone || {}, data.slot_minutes || 60, "День") : "";
  paintHTML(legend, grid ? renderLegendItems(data.time_type) : "");
  if (!grid) {
    paintHTML(table, noteHTML(entry ? "На цей день графіка немає." : `Для черги «${groupName(group)}» тижневого графіка немає.`));
    return;
  }
  if (paintHTML(table, `<h3 class="week-title">${esc(entry.name)}</h3>${grid}`) || reveal) revealNow(table);
}

/* Тижневий графік із кешу: рядок «сьогодні» й поточна година рухаються без запитів. */
function repaintWeek() {
  const shown = state.weekShown;
  const data = shown && state.weekCache.get(shown.key);
  if (data) renderWeek(data, shown.group);
}

/* ---------- годинник ---------- */

/* Позначка «зараз», рядок «сьогодні» й відлік до відключень рухаються разом
   із часом: щойно настає нова хвилина, відкрита вкладка перемальовується з кешу,
   без запитів. Київ зміщений від UTC на цілі години, тож і хвилина та сама.
   force — вкладка браузера знову видима: таймери могли спати. */
function followClock({ force = false } = {}) {
  const minute = Math.floor(clock.now() / 60000);
  if (!force && minute === state.minute) return;
  state.minute = minute;
  if (activeTab() === "today") renderToday();
  else repaintWeek();
}

/* ---------- старт ---------- */

function initControls() {
  $("#sourceSelect").addEventListener("change", changeSource);
  $("#todayGroup").addEventListener("change", () => {
    const group = $("#todayGroup").value;
    chooseGroup(group);
    // Відвідувача зазвичай цікавить одна черга: тижневий графік — для неї ж.
    if (group && state.groups.some((item) => item.code === group)) $("#weekGroup").value = group;
    renderToday({ announce: true });
  });
  $("#weekGroup").addEventListener("change", () => {
    const group = $("#weekGroup").value;
    chooseGroup(group);
    if ([...$("#todayGroup").options].some((option) => option.value === group)) $("#todayGroup").value = group;
    loadWeek();
  });
  $("#weekDay").addEventListener("change", () => loadWeek());
  initThemeToggle($("#themeToggle"));
}

async function boot() {
  // Старе посилання на вкладку адмінки: сторінка одразу переходить туди.
  if (openAdminTab()) return;
  initTabs();
  initControls();
  $("#liveDot").className = "brand__dot is-load";
  // Щосекунди — відлік у шапці й позначка «зараз»; раз на 30 с — стан джерел.
  // Прихована вкладка сервіс не опитує.
  setInterval(() => { paintTick(); followClock(); }, 1000);
  setInterval(() => { if (document.visibilityState !== "hidden") refreshSources(); }, REFRESH_MS);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState !== "visible") return;
    // Графік — одразу з кешу; свіжий стан джерел — окремим запитом.
    paintTick();
    followClock({ force: true });
    refreshSources();
  });
  await refreshSources();
}

document.addEventListener("DOMContentLoaded", boot);
