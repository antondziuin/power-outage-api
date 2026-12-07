/* Спільні функції публічної сторінки, переглядача адмінки та клієнтських сторінок.
   Чистий JS, без збирання.
   Під час завантаження файл лише оголошує функції: DOM використовується
   тільки після виклику, тому його можна виконувати й у тестах Node. */
"use strict";

const STATUS_CLASS = {
  yes: "hour--yes",
  no: "hour--no",
  maybe: "hour--maybe",
  first: "hour--first",
  second: "hour--second",
  mfirst: "hour--mfirst",
  msecond: "hour--msecond",
  planned_off: "hour--no",
  actual_off: "hour--no",
};

const STATUS_LABEL = {
  yes: "Світло є",
  no: "Світла немає",
  maybe: "Можливе відключення",
  first: "Без світла перші 30 хв",
  second: "Без світла останні 30 хв",
  mfirst: "Можливе відключення в перші 30 хв",
  msecond: "Можливе відключення в останні 30 хв",
  true: "Так",
  false: "Ні",
  planned_off: "Заплановане відключення",
  actual_off: "Актуальне відключення",
};

/* Легенда йде від світла до відключень, а не в порядку ключів постачальника. */
const STATUS_ORDER = ["yes", "first", "second", "no", "planned_off", "actual_off", "maybe", "mfirst", "msecond"];

/* Кожен проміжок ділиться на дві половини: on — світло, off — відключення. */
const STATUS_HALVES = {
  yes: ["on", "on"],
  no: ["off", "off"],
  maybe: ["maybe", "maybe"],
  first: ["off", "on"],
  second: ["on", "off"],
  mfirst: ["maybe", "on"],
  msecond: ["on", "maybe"],
  planned_off: ["off", "off"],
  actual_off: ["off", "off"],
};

const DAY_LABELS = ["", "Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Нд"];
const DAY_NAMES = ["", "Понеділок", "Вівторок", "Середа", "Четвер", "П’ятниця", "Субота", "Неділя"];
const GROUP_COLLATOR = new Intl.Collator("uk-UA", { numeric: true });
const KYIV_TZ = "Europe/Kyiv";

/* Годинник можна підмінити в тестах. */
const clock = { now: () => new Date() };

function compareGroupCodes(a, b) {
  return GROUP_COLLATOR.compare(a, b);
}

function esc(value) {
  return String(value ?? "").replace(/[&<>"']/g, (c) =>
    ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

function statusLabel(value, fallback = value) {
  return Object.hasOwn(STATUS_LABEL, value) ? STATUS_LABEL[value] : fallback;
}

function buildingLabel(value) {
  return value === "-" ? "Уся вулиця" : value;
}

/* Природний порядок номерів: 1, 2, 10, 10/А… «Уся вулиця» («-») — першою. */
function sortBuildings(numbers) {
  return [...numbers].sort((a, b) => {
    if (a === "-" || b === "-") return a === b ? 0 : a === "-" ? -1 : 1;
    return GROUP_COLLATOR.compare(a, b);
  });
}

function debounce(fn, ms) {
  let t;
  return (...args) => { clearTimeout(t); t = setTimeout(() => fn(...args), ms); };
}

/* Посилання постачальника відкриваємо лише як http(s). */
function safeHttpURL(value) {
  try {
    const url = new URL(value);
    return ["http:", "https:"].includes(url.protocol) ? url.href : null;
  } catch {
    return null;
  }
}

/* ---------- час ---------- */

function fmtTime(iso) {
  if (!iso) return "—";
  const d = new Date(iso);
  return Number.isNaN(+d) ? iso : d.toLocaleString("uk-UA", { timeZone: KYIV_TZ, dateStyle: "short", timeStyle: "medium" });
}

function fmtShortTime(iso) {
  if (!iso) return "—";
  const d = new Date(iso);
  return Number.isNaN(+d) ? iso : d.toLocaleString("uk-UA", { timeZone: KYIV_TZ, dateStyle: "short", timeStyle: "short" });
}

/* Час оновлення постачальника: ДТЕК дає «08.10.2026 00:19», Миколаїв — ISO. */
function fmtSourceUpdate(value) {
  return /^\d{4}-\d{2}-\d{2}T/.test(value || "") ? fmtShortTime(value) : value;
}

function fmtDate(iso) {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(iso || "");
  if (!match) return iso || "—";
  return new Date(Number(match[1]), Number(match[2]) - 1, Number(match[3]))
    .toLocaleDateString("uk-UA", { dateStyle: "long" });
}

function fmtDayMonth(iso) {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(iso || "");
  if (!match) return iso || "";
  return new Date(Number(match[1]), Number(match[2]) - 1, Number(match[3]))
    .toLocaleDateString("uk-UA", { day: "numeric", month: "long" });
}

function fmtAgo(iso) {
  if (!iso) return "ніколи";
  const secs = Math.max(0, Math.round((clock.now() - new Date(iso)) / 1000));
  if (secs < 60) return `${secs} с тому`;
  if (secs < 3600) return `${Math.round(secs / 60)} хв тому`;
  if (secs < 86400) return `${Math.round(secs / 3600)} год тому`;
  return `${Math.round(secs / 86400)} дн. тому`;
}

/* 130 → «2 год 10 хв». */
function fmtDuration(minutes) {
  const total = Math.max(0, Math.round(minutes));
  const hours = Math.floor(total / 60);
  const rest = total % 60;
  if (!hours) return `${rest} хв`;
  return rest ? `${hours} год ${rest} хв` : `${hours} год`;
}

function fmtClock(minutes) {
  const value = ((Math.round(minutes) % 1440) + 1440) % 1440;
  const text = `${String(Math.floor(value / 60)).padStart(2, "0")}:${String(value % 60).padStart(2, "0")}`;
  return text === "00:00" && minutes > 0 ? "24:00" : text;
}

function dayLabel(label) {
  const names = { today: "Сьогодні", tomorrow: "Завтра", yesterday: "Учора" };
  if (Object.hasOwn(names, label)) return names[label];
  const match = /^today([+-]\d+)$/.exec(label || "");
  if (!match) return label || "";
  const offset = Number(match[1]);
  return offset < 0 ? `${-offset} дн. тому` : `Через ${offset} дн.`;
}

/* Поточні дата, хвилина доби й день тижня (1 — понеділок) за Києвом. */
function kyivNow(date = clock.now()) {
  const parts = {};
  for (const part of new Intl.DateTimeFormat("en-CA", {
    timeZone: KYIV_TZ, year: "numeric", month: "2-digit", day: "2-digit",
    hour: "2-digit", minute: "2-digit", hourCycle: "h23",
  }).formatToParts(date)) parts[part.type] = part.value;
  const iso = `${parts.year}-${parts.month}-${parts.day}`;
  const weekday = new Date(Date.UTC(Number(parts.year), Number(parts.month) - 1, Number(parts.day))).getUTCDay();
  return { date: iso, minutes: Number(parts.hour) * 60 + Number(parts.minute), weekday: weekday || 7 };
}

function daysBetween(fromIso, toIso) {
  const parse = (value) => {
    const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value || "");
    return match ? Date.UTC(Number(match[1]), Number(match[2]) - 1, Number(match[3])) : NaN;
  };
  return Math.round((parse(toIso) - parse(fromIso)) / 86400000);
}

/* ---------- графік ---------- */

function slotBounds(key, windows = {}, slotMinutes = 60) {
  const published = windows?.[key];
  const minutes = (value) => {
    const match = /^(\d{1,2}):(\d{2})$/.exec(value || "");
    return match ? Number(match[1]) * 60 + Number(match[2]) : null;
  };
  let start = minutes(published?.[1]);
  let end = minutes(published?.[2]);
  if (start == null || end == null) {
    const index = Number(key);
    if (!Number.isInteger(index) || index < 1 || index * slotMinutes > 1440) return null;
    start = (index - 1) * slotMinutes;
    end = index * slotMinutes;
  }
  if (end === 0) end = 1440;
  return end > start ? { start, end } : null;
}

function scheduleWindow(key, windows, slotMinutes) {
  const published = windows[key];
  let start = published?.[1], end = published?.[2];
  if (!start || !end) {
    const index = Number(key);
    if (!Number.isInteger(index) || index < 1 || index * slotMinutes > 1440) {
      return { range: `Проміжок ${key}`, label: String(key) };
    }
    start = fmtClock((index - 1) * slotMinutes);
    end = fmtClock(index * slotMinutes);
  }
  if (end === "00:00" && start !== "00:00") end = "24:00";
  const label = slotMinutes === 60 && /:00$/.test(start) && /:00$/.test(end)
    ? `${start.slice(0, -3)}–${end.slice(0, -3)}` : `${start}–${end}`;
  return { range: `${start}–${end}`, label };
}

function scheduleStatusClass(status) {
  if (!Object.hasOwn(STATUS_CLASS, status)) return "hour--unknown";
  return STATUS_CLASS[status] + (status === "planned_off" ? " hour--planned-off" : status === "actual_off" ? " hour--actual-off" : "");
}

function scheduleStatusLabel(status) {
  return Object.hasOwn(STATUS_CLASS, status) ? statusLabel(status) : "Статус невідомий";
}

function scheduleSymbol(status) {
  const half = { first: "first", second: "second", mfirst: "first", msecond: "second" };
  const overlay = Object.hasOwn(half, status) ? `<span class="hour__half hour__half--${half[status]}"></span>` : "";
  const unknown = Object.hasOwn(STATUS_CLASS, status) ? "" : '<span class="hour__unknown">?</span>';
  return `<span class="hour__cell" aria-hidden="true">${overlay}${unknown}</span>`;
}

function scheduleLegendItem(code, label) {
  return `<span class="legend__item"><span class="legend__sw ${scheduleStatusClass(code)}" aria-hidden="true">${scheduleSymbol(code)}</span>${esc(statusLabel(code, label))}</span>`;
}

function orderedTimeTypes(timeType) {
  const rank = (code) => {
    const index = STATUS_ORDER.indexOf(code);
    return index < 0 ? STATUS_ORDER.length : index;
  };
  return Object.entries(timeType || {}).sort(([a], [b]) => rank(a) - rank(b));
}

function renderLegendItems(timeType) {
  return orderedTimeTypes(timeType).map(([code, label]) => scheduleLegendItem(code, label)).join("");
}

/* Ключ проміжку, що містить задану хвилину доби. */
function nowSlotKey(keys, windows, slotMinutes, minutes) {
  for (const key of keys) {
    const bounds = slotBounds(key, windows, slotMinutes);
    if (bounds && bounds.start <= minutes && minutes < bounds.end) return key;
  }
  return null;
}

/* Рядки: { label, secondary, hours, offHours?, possibleHours?, nowMinute?, current? }.
   nowMinute позначає поточний проміжок рядка, current — поточний рядок (день). */
function renderScheduleGrid(rows, windows = {}, slotMinutes = 60, labelHeader = "Черга") {
  const used = rows.flatMap((row) => Object.keys(row.hours || {}));
  if (!used.length) return "";
  const keys = [...new Set([...used, ...Object.keys(windows)])].sort((a, b) => Number(a) - Number(b) || a.localeCompare(b));
  if (!keys.length) return "";
  const labeled = rows.some((row) => row.label != null);
  const stats = rows.some((row) => row.offHours != null || row.possibleHours != null);
  const nowKeys = rows.map((row) => (row.nowMinute == null ? null : nowSlotKey(keys, windows, slotMinutes, row.nowMinute)));
  const headerNow = new Set(nowKeys.filter(Boolean));
  const header = keys.map((key) => {
    const { range, label } = scheduleWindow(key, windows, slotMinutes);
    const now = headerNow.has(key);
    return `<th class="hour__label${now ? " is-now" : ""}" scope="col" title="${esc(range)}${now ? " — зараз" : ""}"><span class="hour__range">${esc(label)}</span></th>`;
  }).join("");
  const body = rows.map((row, index) => `<tr${row.current ? ' class="is-current"' : ""}>
    ${labeled ? `<th class="hour__row-label" scope="row"><strong>${esc(row.label || "")}</strong>${row.secondary ? `<small>${esc(row.secondary)}</small>` : ""}</th>` : ""}
    ${stats ? `<td class="hour__stat">${fmtHours(row.offHours || 0)}</td><td class="hour__stat">${fmtHours(row.possibleHours || 0)}</td>` : ""}
    ${keys.map((key) => {
      const status = row.hours?.[key];
      const now = nowKeys[index] === key;
      const description = `${scheduleWindow(key, windows, slotMinutes).range} — ${scheduleStatusLabel(status)}`;
      return `<td class="hour ${slotMinutes < 60 ? "hour--slot " : ""}${scheduleStatusClass(status)}${now ? " is-now" : ""}" title="${esc(description)}" aria-label="${esc(description)}">${scheduleSymbol(status)}</td>`;
    }).join("")}
  </tr>`).join("");
  return `<div class="schedule-scroll" tabindex="0" role="region" aria-label="Графік відключень за часом, можна прокручувати горизонтально">
    <table class="hours${slotMinutes < 60 ? " hours--slots" : ""}" style="--schedule-columns:${keys.length};--schedule-label-columns:${labeled ? 1 : 0};--schedule-stats-columns:${stats ? 2 : 0}"><thead><tr>
      ${labeled ? `<th class="hour__corner" scope="col">${esc(labelHeader)}</th>` : ""}
      ${stats ? '<th class="hour__stats-head hour__stat" scope="col">Без світла,<br>год</th><th class="hour__stats-head hour__stat" scope="col">Можливо,<br>год</th>' : ""}${header}
    </tr></thead><tbody>${body}</tbody></table>
  </div><p class="schedule-hint">Гортайте графік, щоб побачити всі години →</p>`;
}

function renderHours(hours, windows = {}, slotMinutes = 60) {
  return renderScheduleGrid([{ hours }], windows, slotMinutes);
}

function fmtHours(value) {
  return value ? value.toLocaleString("uk-UA", { maximumFractionDigits: 2 }) : "—";
}

/* Тривалість відключень за статусами комірок, у годинах. */
function scheduleDuration(hours, slotMinutes = 60, possible = false) {
  const weights = possible ? { maybe: 1, mfirst: 0.5, msecond: 0.5 }
    : { no: 1, first: 0.5, second: 0.5, planned_off: 1, actual_off: 1 };
  return Object.values(hours || {}).reduce((sum, value) => sum + (weights[value] || 0), 0) * slotMinutes / 60;
}

/* Прокручує графік так, щоб поточний проміжок був видимим. */
function revealNow(root) {
  if (!root?.querySelectorAll) return;
  for (const scroller of root.querySelectorAll(".schedule-scroll")) {
    const cell = scroller.querySelector("td.is-now, th.is-now");
    if (!cell || scroller.scrollWidth <= scroller.clientWidth) continue;
    const label = scroller.querySelector(".hour__corner, .hour__row-label");
    const offset = cell.offsetLeft - (label ? label.offsetWidth : 0) - cell.offsetWidth * 2;
    scroller.scrollLeft = Math.max(0, offset);
  }
}

/* ---------- «зараз і далі» за графіком ---------- */

/* Відрізки доби [start, end) у хвилинах зі станом on/off/maybe/unknown. */
function daySegments(hours, windows = {}, slotMinutes = 60) {
  const halves = [];
  for (const [key, status] of Object.entries(hours || {})) {
    const bounds = slotBounds(key, windows, slotMinutes);
    if (!bounds) continue;
    const [first, second] = STATUS_HALVES[status] || ["unknown", "unknown"];
    const middle = bounds.start + (bounds.end - bounds.start) / 2;
    halves.push([bounds.start, middle, first], [middle, bounds.end, second]);
  }
  if (!halves.length) return [];
  halves.sort((a, b) => a[0] - b[0]);
  const segments = [];
  const push = (start, end, state) => {
    const last = segments[segments.length - 1];
    if (last && last.state === state && last.end >= start) last.end = Math.max(last.end, end);
    else segments.push({ start, end, state });
  };
  let cursor = 0;
  for (const [start, end, state] of halves) {
    if (end <= cursor) continue;
    if (start > cursor) push(cursor, start, "unknown");
    push(Math.max(start, cursor), end, state);
    cursor = end;
  }
  if (cursor < 1440) push(cursor, 1440, "unknown");
  return segments;
}

/* days: [{ date: "YYYY-MM-DD", hours }]. Хвилини рахуються від півночі «сьогодні». */
function scheduleOutlook(days, windows = {}, slotMinutes = 60, now = kyivNow()) {
  const timeline = [];
  let todayOff = null;
  const sorted = (days || []).filter((day) => day?.date && daysBetween(now.date, day.date) >= 0)
    .sort((a, b) => String(a.date).localeCompare(String(b.date)));
  for (const day of sorted) {
    const offset = daysBetween(now.date, day.date) * 1440;
    const segments = daySegments(day.hours, windows, slotMinutes);
    if (offset === 0) todayOff = segments.filter((s) => s.state === "off").reduce((sum, s) => sum + s.end - s.start, 0);
    for (const segment of segments) {
      const start = segment.start + offset, end = segment.end + offset;
      const last = timeline[timeline.length - 1];
      if (last && last.state === segment.state && last.end === start) last.end = end;
      else timeline.push({ start, end, state: segment.state });
    }
  }
  const t = now.minutes;
  const current = timeline.find((s) => s.start <= t && t < s.end) || null;
  const after = (state) => timeline.find((s) => s.state === state && s !== current && s.start >= t) || null;
  return {
    hasData: timeline.length > 0,
    hasToday: todayOff != null,
    todayOff,
    current,
    nextOff: after("off"),
    nextMaybe: after("maybe"),
    horizon: timeline.length ? timeline[timeline.length - 1].end : 0,
  };
}

function fmtMoment(minutes) {
  // Кінець доби показуємо як 24:00 того ж дня, а не 00:00 наступного.
  const endOfDay = minutes > 0 && minutes % 1440 === 0;
  const day = endOfDay ? minutes / 1440 - 1 : Math.floor(minutes / 1440);
  const clockText = endOfDay ? "24:00" : fmtClock(minutes - day * 1440);
  if (day <= 0) return clockText;
  return day === 1 ? `завтра ${clockText}` : `через ${day} дн. ${clockText}`;
}

function fmtRange(segment) {
  const startDay = Math.floor(segment.start / 1440);
  const prefix = startDay === 0 ? "сьогодні" : startDay === 1 ? "завтра" : `через ${startDay} дн.`;
  const start = fmtClock(segment.start - startDay * 1440);
  const endDay = Math.floor((segment.end - 1) / 1440);
  const endClock = fmtClock(segment.end - endDay * 1440);
  const end = endDay === startDay ? endClock : `${endDay === 1 ? "завтра " : ""}${endClock}`;
  return `${prefix} ${start}–${end}`;
}

const OUTLOOK_STATE = {
  on: { text: "світло є", tone: "on" },
  off: { text: "світла немає", tone: "off" },
  maybe: { text: "можливе відключення", tone: "maybe" },
  unknown: { text: "немає даних", tone: "unknown" },
};

/* Короткий опис для людини; повертає HTML або порожній рядок. */
function renderOutlook(outlook, now = kyivNow()) {
  if (!outlook?.hasData) return "";
  const lines = [];
  const current = outlook.current;
  if (current && current.state !== "unknown") {
    const state = OUTLOOK_STATE[current.state];
    const until = current.end < outlook.horizon || current.end % 1440 === 0 ? ` до ${fmtMoment(current.end)}` : "";
    lines.push(`<p class="outlook__now"><span class="outlook__dot" aria-hidden="true"></span>Зараз за графіком: <strong>${state.text}</strong>${esc(until)}</p>`);
  } else if (!outlook.hasToday) {
    lines.push('<p class="outlook__now"><span class="outlook__dot" aria-hidden="true"></span>Графік на сьогодні не опубліковано</p>');
  }
  if (outlook.nextOff) {
    const wait = outlook.nextOff.start - now.minutes;
    lines.push(`<p class="outlook__next">Наступне відключення: <strong>${esc(fmtRange(outlook.nextOff))}</strong>${wait > 0 ? ` · через ${esc(fmtDuration(wait))}` : ""}</p>`);
  } else if (current?.state !== "off") {
    lines.push('<p class="outlook__next">Відключень за опублікованим графіком більше немає</p>');
  }
  if (outlook.nextMaybe && (!outlook.nextOff || outlook.nextMaybe.start < outlook.nextOff.start)) {
    lines.push(`<p class="outlook__next outlook__next--maybe">Можливе відключення: ${esc(fmtRange(outlook.nextMaybe))}</p>`);
  }
  if (outlook.todayOff) lines.push(`<p class="outlook__total">Сьогодні без світла за графіком: ${esc(fmtDuration(outlook.todayOff))}</p>`);
  const tone = current ? OUTLOOK_STATE[current.state].tone : "unknown";
  return `<div class="outlook outlook--${tone}">${lines.join("")}</div>`;
}

/* ---------- загальні графіки: адмінка й публічна сторінка ---------- */

/* «GPV1.1» → «ГПВ 1.1», «GAV1» → «ГАВ 1», «SGAV1» → «СГАВ 1»; інше — без змін. */
function queueLabel(code) {
  const match = /^(GPV|SGAV|GAV)([^/]+)$/.exec(code || "");
  return match ? `${{ GPV: "ГПВ", GAV: "ГАВ", SGAV: "СГАВ" }[match[1]]} ${match[2]}` : code;
}

/* Картка дня фактичного графіка: черги дня в одній таблиці, підсумок годин у шапці. */
function dayCardHTML(day, timeZone = {}, slotMinutes = 60, now = kyivNow()) {
  const slot = slotMinutes || 60;
  const isToday = day.date === now.date;
  const rows = Object.entries(day.groups || {}).sort(([a], [b]) => compareGroupCodes(a, b)).map(([code, g]) => ({
    label: g.name, secondary: code, hours: g.hours,
    offHours: scheduleDuration(g.hours, slot), possibleHours: scheduleDuration(g.hours, slot, true),
    nowMinute: isToday ? now.minutes : null,
  }));
  let stats = `Черг: ${rows.length}`;
  if (rows.length === 1) {
    const [{ offHours, possibleHours }] = rows;
    stats = offHours ? `Без світла: ${fmtHours(offHours)} год` : "Без відключень за графіком";
    if (possibleHours) stats += ` · можливо: ${fmtHours(possibleHours)} год`;
  }
  // Labels from the snapshot describe its publication day; the open page can
  // cross midnight while keeping the same schedule cached.
  const offset = daysBetween(now.date, day.date);
  const relativeLabel = offset === -1 ? "yesterday" : offset === 0 ? "today" : offset === 1 ? "tomorrow"
    : Number.isFinite(offset) ? `today${offset > 0 ? "+" : ""}${offset}` : "";
  const badge = dayLabel(relativeLabel);
  return `<article class="card">
    <div class="card__head">
      <span class="card__title">${esc(fmtDate(day.date))}</span>
      ${badge ? `<span class="card__badge${isToday ? " card__badge--today" : ""}">${esc(badge)}</span>` : ""}
      <span class="card__stats">${esc(stats)}</span>
    </div>
    <div class="card__body">
      ${renderScheduleGrid(rows, timeZone || {}, slot) || '<p class="muted">Немає даних про черги.</p>'}
    </div>
  </article>`;
}

/* Сьогоднішній графік уже є, а завтрашнього ще немає — кажемо про це прямо,
   з поясненням постачальника, якщо він його дав. */
function tomorrowNoteHTML(days, messages, now = kyivNow()) {
  const offsets = (days || []).map((day) => daysBetween(now.date, day.date));
  if (!offsets.includes(0) || offsets.includes(1)) return "";
  const raw = messages && !Array.isArray(messages) && typeof messages["discon-tomorrow-empty"] === "string"
    ? messages["discon-tomorrow-empty"] : "";
  // Блокові теги розділяють речення пробілом, решта тегів просто зникає.
  const text = raw.replace(/<\/?(?:p|div|br|li|ul|ol|h[1-6])\b[^>]*>/gi, " ").replace(/<[^>]*>/g, "")
    .replace(/\s+/g, " ").trim();
  return `<p class="day-note"><strong>Завтра:</strong> графік ще не опубліковано.${text ? ` ${esc(text)}` : ""}</p>`;
}

/* Черги, які постачальник зараз застосовує (Миколаїв): активні — одразу,
   усі — під спойлером. Порожній рядок, якщо прапорців черг немає. */
function queueStateHTML(flags, fetchedAt) {
  const entries = Object.entries(flags || {}).filter(([code]) => /^(GPV|GAV|SGAV)/.test(code))
    .sort(([a], [b]) => compareGroupCodes(a, b));
  if (!entries.length) return "";
  const chip = ([code, active]) =>
    `<span class="tag${active ? " tag--active" : ""}" title="${active ? "Відключення застосовано" : "Відключення не застосовано"}">${esc(queueLabel(code))} · ${active ? "застосовано" : "не застосовано"}</span>`;
  const active = entries.filter(([, value]) => value);
  return `<p class="small">${active.length
    ? `<strong>Застосовано черг: ${active.length}</strong>`
    : "Зараз постачальник не застосовує жодної черги"} <span class="muted">· за даними на ${esc(fmtTime(fetchedAt))}</span></p>
    ${active.length ? `<div class="legend">${active.map(chip).join("")}</div>` : ""}
    <details><summary>Стан усіх черг (${entries.length})</summary><div class="legend">${entries.map(chip).join("")}</div></details>`;
}

/* Черги для фільтра «Сьогодні»: опубліковані у фактичному графіку, а якщо його
   немає — усі відомі ({ code, name }). Пари [код, назва] у природному порядку. */
function todayGroupEntries(todayData, fallbackGroups = []) {
  const available = new Map();
  for (const day of Object.values(todayData?.days || {})) {
    for (const [code, g] of Object.entries(day.groups || {})) available.set(code, g.name);
  }
  const entries = available.size ? [...available] : (fallbackGroups || []).map((g) => [g.code, g.name]);
  return entries.sort(([a], [b]) => compareGroupCodes(a, b));
}

/* Рядки тижневого графіка однієї черги; поточний день тижня позначено. */
function weekRows(entry, now = kyivNow()) {
  const days = entry?.days || {};
  return Object.keys(days).sort((a, b) => Number(a) - Number(b)).map((d) => ({
    label: days[d]?.weekday || DAY_NAMES[d] || d,
    secondary: Number(d) === now.weekday ? "сьогодні" : "",
    hours: days[d]?.hours || {},
    current: Number(d) === now.weekday,
    nowMinute: Number(d) === now.weekday ? now.minutes : null,
  }));
}

/* ---------- буфер обміну ---------- */

async function copyText(text) {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch { /* Нижче — запасний спосіб. */ }
  try {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.cssText = "position:fixed;top:0;left:0;opacity:0";
    document.body.append(area);
    area.select();
    const copied = document.execCommand("copy");
    area.remove();
    return copied;
  } catch {
    return false;
  }
}

/* ---------- вхід адміністратора ---------- */

/* 401 саме адмінки: сервер позначає її realm="admin". Власна 401 Київ Digital
   («акаунт не авторизовано») такої позначки не має. */
function isAdminAuthError(response) {
  if (response?.status !== 401) return false;
  const header = response.headers?.get?.("WWW-Authenticate") || "";
  return /realm="admin"/i.test(header);
}

/* Перехід без запису в історії: «Назад» з форми входу не повертає на прострочену сторінку. */
function replaceLocation(target) {
  if (typeof location.replace === "function") location.replace(target);
  else if (typeof location.assign === "function") location.assign(target);
  else location.href = target;
}

/* Сесія адмінки завершилася — на форму входу з поверненням на поточну сторінку.
   Відкрита з диска сторінка не може увійти, тож там нічого не робимо. Поки перехід
   уже йде (pending, зокрема під час виходу), повторні виклики нічого не роблять. */
function redirectToAdminLogin() {
  if (typeof location === "undefined" || location.protocol === "file:") return false;
  if (redirectToAdminLogin.pending) return true;
  redirectToAdminLogin.pending = true;
  const back = `${location.pathname || "/"}${location.search || ""}${location.hash || ""}`;
  replaceLocation(`/login?next=${encodeURIComponent(back)}`);
  return true;
}

/* Текст збою запиту для людини. Без відповіді сервера (мережа, сервіс вимкнено) fetch
   кидає TypeError з англійським текстом браузера: «Failed to fetch», «NetworkError when
   attempting to fetch resource.», «Load failed». Пояснення сервера лишаються як є. */
function fetchErrorText(error) {
  if (error?.name === "TypeError") return "немає зв’язку з сервісом";
  return error?.message || String(error ?? "");
}

/* «Вийти» на сторінках адмінки (кнопка #adminLogout): сервер відкликає сесію,
   далі — публічна сторінка. onError показує помилку способом сторінки. */
async function adminLogout(onError) {
  const button = typeof document !== "undefined" ? document.querySelector?.("#adminLogout") ?? null : null;
  if (button?.disabled) return false;
  if (button) button.disabled = true;
  // 401 фонового запиту (таймер, адреси, стан Київ Digital) може прийти вже після
  // відкликання сесії, але до переходу: форма входу не має перебити публічну сторінку.
  redirectToAdminLogin.pending = true;
  try {
    const response = await fetch("/api/admin/logout", { method: "POST", headers: { Accept: "application/json" } });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    replaceLocation("./");
    return true;
  } catch (error) {
    // Сесія ще дійсна: наступна 401 знову відкриє форму входу.
    redirectToAdminLogin.pending = false;
    if (button) button.disabled = false;
    onError?.(`Не вдалося вийти: ${fetchErrorText(error)}`);
    return false;
  }
}

/* ---------- тема ---------- */

const THEME_KEY = "power_theme";

function currentTheme() {
  const explicit = document.documentElement.dataset.theme;
  if (explicit === "light" || explicit === "dark") return explicit;
  return window.matchMedia?.("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

function initThemeToggle(button) {
  if (!button) return;
  const paint = () => {
    const next = currentTheme() === "dark" ? "світлу" : "темну";
    button.title = `Увімкнути ${next} тему`;
    button.setAttribute("aria-label", `Увімкнути ${next} тему`);
    button.dataset.theme = currentTheme();
  };
  button.addEventListener("click", () => {
    const next = currentTheme() === "dark" ? "light" : "dark";
    document.documentElement.dataset.theme = next;
    try { localStorage.setItem(THEME_KEY, next); } catch { /* Сховище недоступне. */ }
    paint();
  });
  window.matchMedia?.("(prefers-color-scheme: dark)").addEventListener?.("change", paint);
  paint();
}

/* ---------- випадний список із пошуком ---------- */

let comboCounter = 0;
let openCombobox = null;

function normalizeSearch(value) {
  return String(value ?? "").toLocaleLowerCase("uk-UA").replace(/[’ʼ`´]/g, "'").replace(/\s+/g, " ").trim();
}

function highlightMatch(label, query) {
  if (!query) return esc(label);
  const index = normalizeSearch(label).indexOf(query);
  // Нормалізація зберігає довжину лише без подвійних пробілів; інакше без підсвічування.
  if (index < 0 || normalizeSearch(label).length !== label.length) return esc(label);
  return `${esc(label.slice(0, index))}<mark>${esc(label.slice(index, index + query.length))}</mark>${esc(label.slice(index + query.length))}`;
}

/* Надбудова над рідним <select> або <input list="…">. Рідний елемент лишається
   джерелом значення: сторінка читає .value і слухає change/input, як і раніше. */
class Combobox {
  constructor(native, { limit = 300, emptyText = "Збігів немає — уточніть запит" } = {}) {
    this.native = native;
    this.kind = native.tagName === "SELECT" ? "select" : "suggest";
    this.limit = limit;
    this.emptyText = emptyText;
    this.id = `combo-${++comboCounter}`;
    this.items = [];
    this.filtered = [];
    this.active = -1;
    this.typed = false;
    this.choosing = false;
    this.loading = false;
    // Користувач чекає на список: щойно підказки завантажаться, він відкриється.
    this.wanted = false;
    native._combo = this;

    const wrap = document.createElement("div");
    wrap.className = `combo combo--${this.kind}`;
    native.parentNode.insertBefore(wrap, native);
    if (this.kind === "select") {
      this.input = document.createElement("input");
      this.input.type = "text";
      this.input.className = "input combo__input";
      this.input.id = `${this.id}-input`;
      wrap.append(this.input, native);
      native.classList.add("combo__native");
      native.tabIndex = -1;
      native.setAttribute("aria-hidden", "true");
      const label = native.closest("label");
      if (label) label.htmlFor = this.input.id;
    } else {
      this.input = native;
      this.source = document.getElementById(native.getAttribute("list"));
      native.removeAttribute("list");
      wrap.append(native);
    }
    this.input.autocomplete = "off";
    this.input.spellcheck = false;
    this.input.setAttribute("role", "combobox");
    this.input.setAttribute("aria-autocomplete", "list");
    this.input.setAttribute("aria-expanded", "false");
    this.listbox = document.createElement("ul");
    this.listbox.className = "combo__list";
    this.listbox.id = `${this.id}-list`;
    this.listbox.setAttribute("role", "listbox");
    this.listbox.hidden = true;
    this.input.setAttribute("aria-controls", this.listbox.id);
    wrap.append(this.listbox);
    this.wrap = wrap;

    this.input.addEventListener("focus", () => {
      this.typed = false;
      this.wanted = true;
      if (this.kind === "select") this.input.select();
      this.show();
    });
    this.input.addEventListener("click", () => { this.wanted = true; this.show(); });
    this.input.addEventListener("input", () => {
      if (this.choosing) return;
      this.typed = true;
      this.wanted = true;
      this.active = -1;
      this.show();
    });
    this.input.addEventListener("keydown", (event) => this.onKey(event));
    this.input.addEventListener("blur", () => setTimeout(() => {
      if (document.activeElement === this.input) return;
      this.wanted = false;
      if (this.kind === "select") this.commitTyped();
      this.hide();
    }, 0));
    this.listbox.addEventListener("mousedown", (event) => event.preventDefault());
    this.listbox.addEventListener("click", (event) => {
      // Список лежить усередині <label>: без preventDefault клік «активує»
      // мітку, і браузер повертає фокус у поле, перебиваючи перехід далі.
      event.preventDefault();
      const option = event.target.closest("[data-index]");
      if (option) this.choose(this.filtered[Number(option.dataset.index)]);
    });
    native.form?.addEventListener("reset", () => setTimeout(() => this.sync(), 0));
    const observer = new MutationObserver(() => this.sync());
    observer.observe(native, { childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ["disabled", "required", "placeholder"] });
    if (this.source) observer.observe(this.source, { childList: true, subtree: true, attributes: true });
    this.sync();
  }

  sync() {
    const options = this.kind === "select" ? [...this.native.options] : [...(this.source?.options || [])];
    this.items = options.filter((option) => option.value !== "")
      .map((option) => {
        const label = (this.kind === "select" ? option.textContent : option.label || option.value).trim() || option.value;
        return { value: option.value, label, search: normalizeSearch(label) };
      });
    if (this.kind === "select") {
      const placeholder = options.find((option) => option.value === "");
      this.input.placeholder = placeholder ? placeholder.textContent.trim() : "Оберіть…";
      this.input.disabled = this.native.disabled;
      this.input.required = this.native.required;
      if (document.activeElement !== this.input || !this.typed) this.input.value = this.selectedLabel();
    }
    this.wrap.classList.toggle("is-disabled", this.input.disabled);
    if (this.input.disabled) {
      this.wanted = false;
      this.hide();
      return;
    }
    if (!this.listbox.hidden) this.render();
    else if (this.wanted && document.activeElement === this.input) this.show();
  }

  setLoading(loading) {
    this.loading = loading;
    this.sync();
  }

  selectedLabel() {
    const option = this.native.selectedOptions?.[0];
    return option && option.value !== "" ? option.textContent.trim() : "";
  }

  query() {
    if (this.kind === "select" && !this.typed) return "";
    return normalizeSearch(this.input.value);
  }

  show() {
    if (this.input.disabled) return this.hide();
    if (this.kind === "suggest" && !this.items.length && !this.input.value.trim()) return this.hide();
    // Закриваємо попередній список одразу, не чекаючи відкладеного blur.
    if (openCombobox && openCombobox !== this) {
      openCombobox.wanted = false;
      openCombobox.hide();
    }
    openCombobox = this;
    this.listbox.hidden = false;
    this.input.setAttribute("aria-expanded", "true");
    this.wrap.classList.add("is-open");
    this.render();
  }

  hide() {
    if (openCombobox === this) openCombobox = null;
    this.listbox.hidden = true;
    this.active = -1;
    this.input.setAttribute("aria-expanded", "false");
    this.input.removeAttribute("aria-activedescendant");
    this.wrap.classList.remove("is-open");
  }

  render() {
    const query = this.query();
    // Обмежуємо кожен рівень окремо: точний збіг може бути наприкінці довідника.
    const ranked = [[], [], []];
    let total = 0;
    for (const item of this.items) {
      if (query && !item.search.includes(query)) continue;
      total += 1;
      const rank = !query || item.search === query ? 0 : item.search.startsWith(query) ? 1 : 2;
      if (ranked[rank].length < this.limit) ranked[rank].push(item);
    }
    const matches = ranked.flat().slice(0, this.limit);
    this.filtered = matches;
    const selected = this.kind === "select" ? this.native.value : null;
    if (this.active >= matches.length) this.active = matches.length - 1;
    this.listbox.innerHTML = matches.map((item, index) =>
      `<li role="option" id="${this.id}-opt-${index}" class="combo__option${index === this.active ? " is-active" : ""}" data-index="${index}" aria-selected="${item.value === selected}">${highlightMatch(item.label, query)}</li>`
    ).join("") + (!matches.length && (query || this.kind === "select") ? `<li class="combo__empty" role="presentation">${esc(this.loading ? "Завантаження варіантів…" : this.items.length ? this.emptyText : "Варіантів поки немає")}</li>` : "")
      + (total > matches.length ? `<li class="combo__more" role="presentation">Показано ${matches.length} з ${total}. Уточніть пошук.</li>` : "");
    if (this.active >= 0) {
      this.input.setAttribute("aria-activedescendant", `${this.id}-opt-${this.active}`);
      this.listbox.querySelector(".is-active")?.scrollIntoView({ block: "nearest" });
    } else {
      this.input.removeAttribute("aria-activedescendant");
      if (selected) this.listbox.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: "nearest" });
    }
  }

  move(step) {
    if (this.listbox.hidden) this.show();
    if (!this.filtered.length) return;
    this.active = this.active < 0 ? (step > 0 ? 0 : this.filtered.length - 1)
      : Math.min(this.filtered.length - 1, Math.max(0, this.active + step));
    this.render();
  }

  onKey(event) {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      this.move(event.key === "ArrowDown" ? 1 : -1);
    } else if (event.key === "Enter" && !this.listbox.hidden) {
      const item = this.filtered[this.active] || (this.filtered.length === 1 ? this.filtered[0] : null);
      if (item) {
        event.preventDefault();
        this.choose(item);
      } else if (this.kind === "select") {
        event.preventDefault();
      }
    } else if (event.key === "Escape" && !this.listbox.hidden) {
      event.preventDefault();
      event.stopPropagation();
      if (this.kind === "select") this.input.value = this.selectedLabel();
      this.typed = false;
      this.wanted = false;
      this.hide();
    } else if (event.key === "Tab" && !this.listbox.hidden && this.active >= 0) {
      this.choose(this.filtered[this.active]);
    }
  }

  commitTyped() {
    const query = normalizeSearch(this.input.value);
    const exact = query && this.items.find((item) => item.search === query);
    if (exact) this.choose(exact);
    else this.input.value = this.selectedLabel();
    this.typed = false;
  }

  /* Фокус лишається там, де він є: обробник change сторінки може сам
     перевести користувача до наступного поля. */
  choose(item) {
    if (!item) return;
    this.choosing = true;
    try {
      if (this.kind === "select") {
        this.input.value = item.label;
        if (this.native.value !== item.value) {
          this.native.value = item.value;
          this.native.dispatchEvent(new Event("change", { bubbles: true }));
        }
      } else if (this.input.value !== item.value) {
        this.input.value = item.value;
        this.input.dispatchEvent(new Event("input", { bubbles: true }));
        this.input.dispatchEvent(new Event("change", { bubbles: true }));
      }
    } finally {
      this.choosing = false;
    }
    this.typed = false;
    this.wanted = false;
    this.hide();
  }

  /* MutationObserver спрацьовує асинхронно: щойно ввімкнений <select> ще може
     здаватися вимкненим, тому перед фокусом стан звіряється напряму. */
  focus() {
    this.sync();
    this.input.focus();
  }
}

function enhanceCombobox(native, options) {
  if (!native || native._combo || typeof MutationObserver === "undefined") return native?._combo || null;
  return new Combobox(native, options);
}
