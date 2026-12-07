/* Сторінка Київ Digital: авторизація, підписки DTEK і живий потік push.
   Спільні функції (екранування, час, тема) — у common.js. */
"use strict";

const kdState = {
  authorized: false,
  accountKey: null, // ID профілю та телефон із останнього прийнятого статусу
  accountRevision: 0, // інвалідує відповіді запитів попереднього акаунта
  topPushId: 0,
  stream: null,
  streamTimer: null, // відкладене перепід’єднання закритого потоку
  streamWatchdog: null, // граничний час відкриття потоку та очікування heartbeat
  fallbackTimer: null, // читання збереженої історії, поки потік недоступний
  streamStopped: false,
  streamDelay: 0, // пауза останнього перепід’єднання, мс; 0 — потік працював
  streamLost: false, // потік обривався після останнього відкриття
  adminSessionEnded: false, // сервер відповів 401 адмінки: сторінка йде на форму входу
  statusHTML: "", // розмітка, востаннє записана в #kdStatus
  submitting: false,
  busyText: "",
  captcha: null,
  smsRetryAt: 0,
  smsRetryTimer: null,
  streetRequestId: 0,
  aoRequestId: 0,
  statusRequestId: 0,
  subsRequestId: 0,
  notificationSaves: new Set(),
  subsReloadRevision: null,
  pushes: [],
  pushesRequest: null,
  notifications: readJSON("kd_notifs", {}), // останній відомий стан сповіщень за адресою
};

const kd$ = (id) => document.getElementById(id);

/* Як і на клієнтській сторінці: з сервера — той самий origin, із диска — localStorage. */
const kdBase = (() => {
  if (location.protocol !== "file:") return location.origin;
  let saved;
  try { saved = localStorage.getItem("dtek_api"); } catch { /* Сховище недоступне. */ }
  return (new URLSearchParams(location.search).get("api") || saved || "http://127.0.0.1:8000").replace(/\/$/, "");
})();

function readJSON(key, fallback) {
  try { return JSON.parse(localStorage.getItem(key)) ?? fallback; } catch { return fallback; }
}

function writeJSON(key, value) {
  try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* Сховище недоступне. */ }
}

/* ---------- запити до API ---------- */

function kdSafeCaptchaLink(value) {
  if (typeof value !== "string") return "";
  try {
    const url = new URL(value);
    return ["http:", "https:"].includes(url.protocol) ? url.href : "";
  } catch { return ""; }
}

async function kdAPI(path, options = {}) {
  const { timeoutMs, ...fetchOptions } = options;
  const controller = timeoutMs ? new AbortController() : null;
  const timer = controller ? setTimeout(() => controller.abort(), timeoutMs) : null;
  try {
    const response = await fetch(kdBase + path, {
      ...fetchOptions,
      ...(controller ? { signal: controller.signal } : {}),
      headers: { Accept: "application/json", ...(options.body ? { "Content-Type": "application/json" } : {}) },
    });
    let data = null;
    try { data = await response.json(); } catch { /* Відповідь не JSON. */ }
    if (controller?.signal.aborted) throw new Error("Час очікування відповіді вичерпано");
    if (!response.ok) {
      // 401 адмінки (realm="admin"): сесія завершилася — на форму входу.
      // Власна 401 Kyiv Digital («потрібна авторизація») такої позначки не має й лишається звичайною помилкою.
      if (isAdminAuthError(response)) {
        kdState.adminSessionEnded = true;
        kdStopStream();
        redirectToAdminLogin();
      }
      const detail = data?.detail;
      const message = typeof detail === "string" ? detail
        : typeof detail?.message === "string" ? detail.message : `HTTP ${response.status}`;
      const error = new Error(message);
      error.status = response.status;
      error.recaptchaLink = kdSafeCaptchaLink(detail?.recaptcha_link);
      error.recaptchaSiteKey = typeof detail?.recaptcha_site_key === "string" ? detail.recaptcha_site_key : "";
      throw error;
    }
    return data ?? {};
  } catch (error) {
    if (controller?.signal.aborted) throw new Error("Час очікування відповіді вичерпано");
    throw error;
  } finally {
    if (timer != null) clearTimeout(timer);
  }
}

function kdPost(path, body) {
  return kdAPI(path, { method: "POST", body: JSON.stringify(body) });
}

function kdToast(message, isError = false) {
  const box = kd$("toast");
  box.hidden = false;
  box.textContent = message;
  box.className = isError ? "toast is-error" : "toast";
  clearTimeout(kdToast.timer);
  kdToast.timer = setTimeout(() => { box.hidden = true; }, isError ? 6000 : 3500);
}

/* Той самий текст не переписуємо: role="status" озвучив би його знову (напр. та сама
   помилка стану на кожному повторі потоку). */
function kdNotice(id, text, error = false) {
  const box = kd$(id);
  const value = text || "";
  if (box.hidden !== !value) box.hidden = !value;
  if (box.textContent !== value) box.textContent = value;
  box.classList.toggle("is-error", error);
}

/* ---------- чисті перетворення даних ---------- */

const KD_KIND = {
  blackout: { label: "відключення", cls: "kd-kind--blackout" },
  air_alert: { label: "повітряна тривога", cls: "kd-kind--air" },
  dtek_schedule: { label: "зміни графіка", cls: "kd-kind--schedule" },
  dtek_widget: { label: "віджет", cls: "kd-kind--widget" },
  other: { label: "інше", cls: "kd-kind--other" },
};

function kdKindMeta(kind) {
  return KD_KIND[kind] || KD_KIND.other;
}

/* Форми підказок у каталозі різняться — вирівнюємо їх за першими наявними полями. */
function kdStreetLabel(item) {
  return String(item.title || item.name || item.street || item.text || item.label || item.value || item.id || "");
}

function kdAoValue(item) {
  return String(item.ao ?? item.id ?? item.value ?? "");
}

function kdAoLabel(item) {
  return String(item.title || item.name || item.house || item.number || item.building || item.text || kdAoValue(item));
}

function kdSubTitle(sub) {
  const obj = sub.payload || sub;
  return String(obj.title || obj.name || (obj.street ? `${obj.street}, ${obj.house || "?"}` : "") || `Адреса #${sub.id}`);
}

function kdSubIsOutage(status) {
  return /OUTAGE|BLACKOUT|OFF/i.test(String(status?.type || ""));
}

function kdPushHTML(push) {
  const kind = kdKindMeta(push.kind);
  const meta = [`id #${push.id}`];
  if (push.aoid) meta.push(`адреса ${push.aoid}`);
  if (push.persistent_id) meta.push(`pid ${push.persistent_id}`);
  const raw = JSON.stringify(push.data || {}, null, 2);
  return `<li class="kd-push" data-id="${Number(push.id) || 0}">
    <span class="kd-push__head"><span class="kd-kind ${kind.cls}">${esc(kind.label)}</span>
      <span class="kd-push__title">${esc(push.title || "(без заголовка)")}</span></span>
    <span class="kd-push__time">${esc(fmtShortTime(push.received_at))}</span>
    ${push.description ? `<p class="kd-push__text">${esc(push.description)}</p>` : ""}
    <span class="kd-push__meta">${esc(meta.join(" · "))}</span>
    <details><summary>дані повідомлення</summary><pre>${esc(raw)}</pre></details>
  </li>`;
}

/* ---------- стан акаунта ---------- */

function kdStatusRows(status) {
  const rows = [];
  rows.push(["Акаунт", status.authorized
    ? `авторизовано${status.phone ? `: ${esc(status.phone)}` : ""}${status.profile?.name ? ` (${esc(status.profile.name)})` : ""}`
    : "не авторизовано"]);
  rows.push(["FCM-пристрій", status.google_registered
    ? `зареєстровано${status.fcm_token_preview ? ` (${esc(status.fcm_token_preview)}…)` : ""}`
    : "не зареєстрований"]);
  // Час з’єднання — точний, а не «N хв тому»: блок не перемальовується щохвилини,
  // тож відносний час застарівав би, а кожна перевірка давала б нову розмітку.
  rows.push(["Push-слухач", status.listener_running
    ? `працює${status.connected_at ? ` · з’єднано ${esc(fmtShortTime(status.connected_at))}` : ""}`
    : "зупинено"]);
  if (status.last_error) rows.push(["Остання помилка", `<span class="kd-sub__status--off">${esc(status.last_error)}</span>`]);
  rows.push(["Підписок", String(status.subscriptions ?? 0)]);
  rows.push(["Сповіщень у базі", String(status.pushes ?? 0)]);
  return rows.map(([label, value]) => `<dt>${esc(label)}</dt><dd>${value}</dd>`).join("");
}

const KD_STATUS_FAILED = "Не вдалося отримати стан";

async function kdLoadStatus() {
  const requestId = ++kdState.statusRequestId;
  let status;
  try {
    status = await kdAPI("/api/kd/status", { timeoutMs: 15000 });
  } catch (error) {
    if (requestId !== kdState.statusRequestId || kdState.adminSessionEnded) return null;
    kdSetPill("сервер недоступний", "is-error");
    kdNotice("kdAuthStatus", `${KD_STATUS_FAILED}: ${error.message}`, true);
    return null;
  }
  if (requestId !== kdState.statusRequestId || kdState.adminSessionEnded) return null;
  // Сервіс знову відповідає: застаріла помилка стану (інші повідомлення не чіпаємо).
  if (kd$("kdAuthStatus").textContent.startsWith(`${KD_STATUS_FAILED}:`)) kdNotice("kdAuthStatus", "");
  // Блок стану — aria-live: перезаписуємо лише змінений, інакше кожен повтор потоку
  // (раз на 5–60 с) змушував би зчитувач екрана перечитувати його повністю.
  const rows = kdStatusRows(status);
  if (rows !== kdState.statusHTML) {
    kdState.statusHTML = rows;
    kd$("kdStatus").innerHTML = rows;
  }
  if (!status.enabled) {
    kdSetPill("вимкнено (KD_ENABLED=0)", "is-error");
  } else if (status.authorized && status.listener_running) {
    kdSetPill("увімкнено", "is-ok");
  } else if (status.authorized) {
    kdSetPill("слухач зупинено", "is-warn");
  } else {
    kdSetPill("потрібна авторизація", "is-warn");
  }
  const wasAuthorized = kdState.authorized;
  const accountKey = status.authorized
    ? JSON.stringify([status.profile?.id ?? null, status.phone ?? null]) : null;
  const accountChanged = wasAuthorized && kdState.accountKey !== null && kdState.accountKey !== accountKey;
  if (accountChanged || (wasAuthorized && !status.authorized)) kdResetAccountData();
  kdState.accountKey = accountKey;
  kdState.authorized = !!status.authorized;
  kd$("kdAuthForm").hidden = status.authorized;
  kd$("kdLogoutRow").hidden = !status.authorized;
  kd$("searchCard").hidden = !status.authorized;
  kd$("subsSection").hidden = !status.authorized;
  if (status.authorized && status.phone) kd$("kdPhone").value = status.phone;
  // Статус може прийти зі стартового запиту, входу або SSE. Саме прийнятий
  // перехід запускає список, навіть якщо запит ініціатора вже застарів.
  if (kdState.authorized && (!wasAuthorized || accountChanged)) kdLoadSubs();
  return status;
}

function kdResetAccountData() {
  kdState.accountRevision += 1;
  kdState.subsRequestId += 1;
  kdState.subsReloadRevision = null;
  kdState.notifications = {};
  writeJSON("kd_notifs", kdState.notifications);
  kd$("kdSearchForm").reset();
  kdResetStreet();
  kdNotice("kdSearchStatus", "");
  kd$("kdSubsList").innerHTML = "";
  kd$("kdSubsEmpty").hidden = true;
}

function kdSetPill(text, cls) {
  const pill = kd$("kdAuthPill");
  pill.textContent = text;
  pill.className = `kd-pill ${cls || ""}`.trim();
}

/* ---------- авторизація ---------- */

let kdCaptchaApiPromise = null;
const KD_CAPTCHA_API_TIMEOUT = 20000;

function kdLoadCaptchaAPI() {
  if (typeof window.grecaptcha?.render === "function") return Promise.resolve(window.grecaptcha);
  if (kdCaptchaApiPromise) return kdCaptchaApiPromise;
  kdCaptchaApiPromise = new Promise((resolve, reject) => {
    const script = document.createElement("script");
    let settled = false;
    let timer;
    const finish = (error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      script.onerror = null;
      if (window.kdCaptchaOnLoad === onLoad) delete window.kdCaptchaOnLoad;
      if (error) {
        script.remove();
        reject(error);
      } else resolve(window.grecaptcha);
    };
    const onLoad = () => finish(typeof window.grecaptcha?.render === "function" ? null
      : new Error("Не вдалося завантажити CAPTCHA. Спробуйте оновити перевірку."));
    window.kdCaptchaOnLoad = onLoad;
    script.src = "https://www.google.com/recaptcha/api.js?onload=kdCaptchaOnLoad&render=explicit&hl=uk";
    script.async = true;
    script.defer = true;
    script.onerror = () => finish(new Error("Не вдалося завантажити CAPTCHA. Перевірте з’єднання та оновіть перевірку."));
    timer = setTimeout(() => finish(new Error("Завантаження CAPTCHA триває надто довго. Перевірте з’єднання та оновіть перевірку.")), KD_CAPTCHA_API_TIMEOUT);
    document.head.appendChild(script);
  }).catch((error) => { kdCaptchaApiPromise = null; throw error; });
  return kdCaptchaApiPromise;
}

function kdDropCaptchaWidget(captcha) {
  if (captcha?.widgetId != null) {
    try { window.grecaptcha?.reset(captcha.widgetId); } catch { /* Віджет вже видалений. */ }
    captcha.widgetId = null;
  }
  kd$("kdCaptchaWidget").replaceChildren();
}

function kdClearCaptcha() {
  const captcha = kdState.captcha;
  kdState.captcha = null;
  captcha?.submittedTokens?.clear();
  if (captcha?.busy) kdSetBusy(false);
  kdDropCaptchaWidget(captcha);
  kd$("kdCaptcha").hidden = true;
  kd$("kdCaptchaMessage").textContent = "";
  kd$("kdCaptchaProgress").textContent = "";
  kd$("kdCaptchaToken").value = "";
  kd$("kdCaptchaOpen").hidden = true;
  kd$("kdCaptchaOpen").removeAttribute("href");
  kd$("kdCode").disabled = kdState.submitting;
}

function kdShowCaptcha(error, phone, operation = "login", code = "") {
  kdClearCaptcha();
  const link = kdSafeCaptchaLink(error.recaptchaLink);
  const captcha = { phone, link, siteKey: error.recaptchaSiteKey || "", operation, code,
    widgetId: null, tokenUsed: false, submittedTokens: new Set() };
  kdState.captcha = captcha;
  kd$("kdCaptcha").hidden = false;
  kd$("kdCaptchaMessage").textContent = error.message;
  kd$("kdCaptchaOpen").hidden = !link;
  if (link) kd$("kdCaptchaOpen").href = link;
  else kd$("kdCaptchaOpen").removeAttribute("href");
  kd$("kdCaptchaHint").textContent = operation === "verify"
    ? "Пройдіть CAPTCHA нижче. Після перевірки сервер повторить підтвердження вашого SMS-коду."
    : "Пройдіть CAPTCHA нижче. Після перевірки сервер повторить надсилання SMS-коду.";
  kd$("kdCodeRow").hidden = operation !== "verify";
  kd$("kdCode").value = operation === "verify" ? code : "";
  kd$("kdCode").disabled = kdState.submitting || operation === "verify";
  kd$("kdCaptchaReload").hidden = true;
  if (captcha.siteKey) kdRenderCaptcha(captcha);
  else kdNotice("kdCaptchaProgress", "Kyiv Digital не повернув ключ для перевірки на цій сторінці. Повторіть надсилання запиту або скористайтеся ручним передаванням результату нижче.", true);
  kdNotice("kdAuthStatus", "");
}

function kdCaptchaCurrent(captcha) {
  return kdState.captcha === captcha && kd$("kdPhone").value.trim() === captcha.phone;
}

function kdCaptchaProblem(captcha, message) {
  if (!kdCaptchaCurrent(captcha) || captcha.busy) return;
  captcha.tokenUsed = false;
  kdNotice("kdCaptchaProgress", message, true);
}

async function kdRenderCaptcha(captcha) {
  const generation = (captcha.widgetGeneration || 0) + 1;
  captcha.widgetGeneration = generation;
  const currentWidget = () => kdCaptchaCurrent(captcha) && captcha.widgetGeneration === generation;
  kdNotice("kdCaptchaProgress", "Завантажуємо CAPTCHA…");
  try {
    const api = await kdLoadCaptchaAPI();
    if (!currentWidget() || captcha.tokenUsed) return;
    kdDropCaptchaWidget(captcha);
    const container = document.createElement("div");
    kd$("kdCaptchaWidget").appendChild(container);
    captcha.widgetId = api.render(container, {
      sitekey: captcha.siteKey,
      callback: (token) => { if (currentWidget()) return kdUseCaptchaToken(captcha, token); },
      "expired-callback": () => {
        if (currentWidget()) kdCaptchaProblem(captcha, "Час дії CAPTCHA минув. Пройдіть перевірку ще раз.");
      },
      "error-callback": () => {
        if (!currentWidget()) return;
        kdCaptchaProblem(captcha, "Не вдалося завершити CAPTCHA. Перевірте з’єднання та оновіть перевірку.");
        if (kdCaptchaCurrent(captcha)) kd$("kdCaptchaReload").hidden = false;
      },
      theme: document.documentElement?.dataset.theme === "dark" ? "dark" : "light",
    });
    kdNotice("kdCaptchaProgress", "");
    kd$("kdCaptchaReload").hidden = true;
  } catch (error) {
    if (!currentWidget()) return;
    kdCaptchaProblem(captcha, error.message);
    if (kdCaptchaCurrent(captcha)) kd$("kdCaptchaReload").hidden = false;
  }
}

async function kdUseCaptchaToken(captcha, value) {
  if (kdState.submitting || !kdCaptchaCurrent(captcha) || captcha.tokenUsed || typeof value !== "string" || !value.trim()) return;
  const token = value.trim();
  if (captcha.submittedTokens.has(token)) return;
  captcha.submittedTokens.add(token);
  captcha.tokenUsed = true;
  const body = { phone: captcha.phone, recaptcha_token: token };
  if (captcha.operation === "verify") body.code = captcha.code;
  captcha.busy = true;
  kdSetBusy(true, "Надсилаємо результат перевірки…");
  kd$("kdCaptchaToken").value = "";
  try {
    const result = await kdPost(`/api/kd/${captcha.operation}`, body);
    if (!kdCaptchaCurrent(captcha)) return;
    captcha.completed = true;
    if (captcha.operation === "verify") await kdCompleteVerify(result);
    else kdCompleteLogin(captcha.phone, result);
  } catch (error) {
    if (!kdCaptchaCurrent(captcha)) return;
    if (error.status === 423) {
      const submittedTokens = new Set(captcha.submittedTokens);
      kdShowCaptcha(error, captcha.phone, captcha.operation, captcha.code);
      kdState.captcha.submittedTokens = submittedTokens;
      kdSetBusy(false);
    }
    else {
      captcha.tokenUsed = false;
      if (captcha.widgetId != null) {
        try { window.grecaptcha?.reset(captcha.widgetId); } catch { /* Віджет вже видалений. */ }
      }
      let message = error.message;
      // Помилка 5xx після CAPTCHA: сервер міг встигнути надіслати SMS.
      if (error.status >= 500) {
        message += ". Сервер Kyiv Digital міг надіслати SMS попри помилку — "
                 + "спробуйте ввести код або повторіть за хвилину.";
      }
      kdNotice("kdCaptchaProgress", message, true);
    }
  } finally {
    if (kdState.captcha === captcha) {
      captcha.busy = false;
      kdSetBusy(false);
    }
  }
}

async function kdSubmitCaptchaToken() {
  const captcha = kdState.captcha;
  if (!captcha || kdState.submitting) return;
  if (!kdCaptchaCurrent(captcha)) { kdClearCaptcha(); return; }
  const token = kd$("kdCaptchaToken").value.trim();
  if (!token) { kdNotice("kdCaptchaProgress", "Вставте результат перевірки", true); return; }
  if (captcha.submittedTokens.has(token)) {
    kdNotice("kdCaptchaProgress", "Цей результат вже надіслано. Пройдіть CAPTCHA ще раз і вставте новий результат.", true);
    return;
  }
  await kdUseCaptchaToken(captcha, token);
}

function kdUpdateSendCode() {
  clearTimeout(kdState.smsRetryTimer);
  const seconds = Math.max(0, Math.ceil((kdState.smsRetryAt - Date.now()) / 1000));
  kd$("kdSendCode").disabled = kdState.submitting || seconds > 0;
  kd$("kdSendCode").textContent = kdState.submitting && kdState.busyText.includes("код") ? kdState.busyText
    : seconds ? `Повторити через ${seconds} с` : "Надіслати код";
  kdState.smsRetryTimer = seconds ? setTimeout(kdUpdateSendCode, 1000) : null;
}

function kdClearSmsRetry() {
  kdState.smsRetryAt = 0;
  kdUpdateSendCode();
}

function kdCompleteLogin(phone, result) {
  if (kdState.captcha) kdState.captcha.completed = true;
  kdClearCaptcha();
  kdNotice("kdAuthStatus", `Код надіслано на ${phone}`);
  kd$("kdCode").value = "";
  kd$("kdCodeRow").hidden = false;
  kd$("kdCode").focus();
  kdState.smsRetryAt = Date.now() + Math.max(0, Number(result?.retry_after) || 0) * 1000;
  kdUpdateSendCode();
}

async function kdCompleteVerify(result) {
  if (kdState.captcha) kdState.captcha.completed = true;
  kdClearCaptcha();
  kdClearSmsRetry();
  kdNotice("kdAuthStatus", "");
  kd$("kdCode").value = "";
  kdToast(result?.profile?.name ? `Вітаємо, ${result.profile.name}!` : "Авторизовано");
  await kdReloadAfterAuth();
}

function kdResetPhoneAuth() {
  kdClearCaptcha();
  kdClearSmsRetry();
  kd$("kdCode").value = "";
  kd$("kdCodeRow").hidden = true;
  kdNotice("kdAuthStatus", "");
}

async function kdSendCode() {
  if (kdState.submitting || Date.now() < kdState.smsRetryAt) return;
  const phone = kd$("kdPhone").value.trim();
  if (!phone) { kdNotice("kdAuthStatus", "Введіть номер телефону", true); return; }
  kdClearCaptcha();
  kdSetBusy(true, "Надсилаємо код…");
  try {
    const result = await kdPost("/api/kd/login", { phone });
    kdCompleteLogin(phone, result);
  } catch (error) {
    if (error.status === 423) kdShowCaptcha(error, phone);
    else if (error.status >= 500) kdNotice("kdAuthStatus",
      `${error.message}. Сервер Kyiv Digital недоступний — спробуйте ще раз за хвилину.`, true);
    else kdNotice("kdAuthStatus", error.message, true);
  } finally {
    kdSetBusy(false);
  }
}

async function kdVerifyCode() {
  if (kdState.submitting) return;
  const phone = kd$("kdPhone").value.trim();
  const code = kd$("kdCode").value.trim();
  if (!code) { kdNotice("kdAuthStatus", "Введіть код з SMS", true); return; }
  kdClearCaptcha();
  kdSetBusy(true, "Підтверджуємо…");
  try {
    const result = await kdPost("/api/kd/verify", { phone, code });
    await kdCompleteVerify(result);
  } catch (error) {
    if (error.status === 423) kdShowCaptcha(error, phone, "verify", code);
    else kdNotice("kdAuthStatus", error.message, true);
  } finally {
    kdSetBusy(false);
  }
}

async function kdLogout() {
  if (!confirm("Вийти з акаунта Київ Digital? Push-слухач зупиниться.")) return;
  try {
    await kdPost("/api/kd/logout", {});
    // Запити, розпочаті до виходу, ще можуть повернути стан попереднього сеансу.
    kdState.statusRequestId += 1;
    kdResetAccountData();
    kdState.accountKey = null;
    kdState.authorized = false;
    kd$("kdCode").value = "";
    kdClearCaptcha();
    kdClearSmsRetry();
    kdToast("Сеанс завершено");
    kd$("kdAuthForm").hidden = false;
    kd$("kdCodeRow").hidden = true;
    kd$("kdLogoutRow").hidden = true;
    kd$("subsSection").hidden = true;
    kd$("searchCard").hidden = true;
    await kdLoadStatus();
  } catch (error) {
    kdToast(`Не вдалося вийти: ${error.message}`, true);
  }
}

function kdSetBusy(busy, text = "") {
  kdState.submitting = busy;
  kdState.busyText = text;
  kd$("kdVerify").disabled = busy;
  kd$("kdPhone").disabled = busy;
  kd$("kdCode").disabled = busy || kdState.captcha?.operation === "verify";
  kd$("kdCaptchaReload").disabled = busy;
  kd$("kdCaptchaSubmit").disabled = busy;
  kd$("kdCaptchaToken").disabled = busy;
  kdUpdateSendCode();
  kd$("kdVerify").textContent = busy && text.includes("Підтвер") ? text : "Підтвердити";
}

async function kdReloadAfterAuth() {
  await kdLoadStatus();
  if (kdState.authorized) {
    await kdLoadPushes();
  }
}

/* ---------- підписки ---------- */

function kdHasNotificationSaves() {
  return [...kdState.notificationSaves].some((save) => save.revision === kdState.accountRevision);
}

async function kdLoadSubs() {
  if (!kdState.authorized || kdState.adminSessionEnded) return;
  // Не замінюємо рядки, поки вони зберігаються. Кілька оновлень зводимо до
  // одного читання після завершення всіх збережень поточного акаунта.
  if (kdHasNotificationSaves()) {
    kdState.subsReloadRevision = kdState.accountRevision;
    return;
  }
  kdState.subsReloadRevision = null;
  const requestId = ++kdState.subsRequestId;
  try {
    const data = await kdAPI("/api/kd/subscriptions");
    if (requestId !== kdState.subsRequestId || !kdState.authorized || kdState.adminSessionEnded) return;
    kdRenderSubs(data.objects || []);
    if (kd$("kdSearchStatus").textContent.startsWith("Підписки: ")) kdNotice("kdSearchStatus", "");
  } catch (error) {
    if (requestId !== kdState.subsRequestId || !kdState.authorized || kdState.adminSessionEnded) return;
    kdNotice("kdSearchStatus", `Підписки: ${error.message}`, true);
  }
}

function kdRenderSubs(objects) {
  kd$("kdSubsEmpty").hidden = objects.length > 0;
  kd$("kdSubsList").innerHTML = objects.map((obj) => {
    const notifications = obj.notifications || kdState.notifications[obj.id] || { enabled: true, at_night: false };
    const title = esc(obj.title || obj.name || `Адреса #${obj.id}`);
    const metaParts = [];
    if (obj.sub_title) metaParts.push(obj.sub_title);
    if (obj.label) metaParts.push(`мітка: ${obj.label}`);
    if (obj.added_at) metaParts.push(`додано ${fmtShortTime(obj.added_at)}`);
    const status = obj.status || null;
    if (status?.text) metaParts.push(status.text);
    return `<li class="kd-sub" data-id="${Number(obj.id)}">
      <span class="kd-sub__title">${title}</span>
      <span class="kd-sub__meta">${metaParts.map((p) => esc(String(p))).join(" · ")}
        ${status && kdSubIsOutage(status) ? '<span class="kd-sub__status kd-sub__status--off" hidden></span>' : ""}</span>
      <span class="kd-sub__actions">
        <label class="check"><input type="checkbox" data-role="enabled"${notifications.enabled ? " checked" : ""}> сповіщення</label>
        <label class="check" title="Серверний режим «не турбувати вночі»: з 22:00 до 8:00 сповіщення не заважать. У протоколі це поле at_night."><input type="checkbox" data-role="at_night"${notifications.at_night ? " checked" : ""}> не турбувати вночі</label>
        <button class="kd-sub__remove" type="button">Видалити</button>
      </span>
    </li>`;
  }).join("");
}

function kdNotifBody(row) {
  return {
    enabled: !!row.querySelector('[data-role="enabled"]').checked,
    at_night: !!row.querySelector('[data-role="at_night"]').checked,
  };
}

async function kdSaveNotifications(row) {
  const id = Number(row.dataset.id);
  if (row.classList.contains("is-pending") || [...kdState.notificationSaves].some(
    (save) => save.id === id && save.revision === kdState.accountRevision)) return;
  const body = kdNotifBody(row);
  const controls = [...row.querySelectorAll("input, button")].map((control) => [control, control.disabled]);
  const save = { id, revision: kdState.accountRevision };
  kdState.notificationSaves.add(save);
  kdState.subsRequestId += 1;
  row.classList.add("is-pending");
  for (const [control] of controls) control.disabled = true;
  try {
    const saved = await kdAPI(`/api/kd/subscriptions/${id}/notifications`, {
      method: "PUT", body: JSON.stringify(body),
    });
    if (save.revision !== kdState.accountRevision || kdState.adminSessionEnded) return;
    const state = { enabled: !!saved.enabled, at_night: !!saved.at_night };
    kdState.notifications[id] = state;
    writeJSON("kd_notifs", kdState.notifications);
    row.querySelector('[data-role="enabled"]').checked = state.enabled;
    row.querySelector('[data-role="at_night"]').checked = state.at_night;
    kdToast("Налаштування сповіщень збережено");
  } catch (error) {
    if (save.revision !== kdState.accountRevision || kdState.adminSessionEnded) return;
    kdToast(`Не вдалося зберегти: ${error.message}`, true);
    await kdLoadSubs();
  } finally {
    for (const [control, disabled] of controls) control.disabled = disabled;
    row.classList.remove("is-pending");
    kdState.notificationSaves.delete(save);
    if (save.revision === kdState.accountRevision
      && kdState.subsReloadRevision === kdState.accountRevision && !kdHasNotificationSaves()) {
      kdState.subsReloadRevision = null;
      kdLoadSubs();
    }
  }
}

async function kdRemoveSub(row) {
  const id = Number(row.dataset.id);
  if (!confirm("Видалити адресу з підписок Київ Digital?")) return;
  row.classList.add("is-pending");
  try {
    await kdAPI(`/api/kd/subscriptions/${id}`, { method: "DELETE" });
    kdToast("Підписку видалено");
    await Promise.allSettled([kdLoadSubs(), kdLoadStatus()]);
  } catch (error) {
    row.classList.remove("is-pending");
    kdToast(`Не вдалося видалити: ${error.message}`, true);
  }
}

/* ---------- пошук адрес ---------- */

function kdFillOptions(select, items, labelOf, valueOf) {
  const available = items.filter((item) => valueOf(item));
  select.innerHTML = '<option value="">Оберіть зі знайдених</option>' + available
    .map((item, index) => `<option value="${esc(valueOf(item))}" data-index="${index}">${esc(labelOf(item))}</option>`)
    .join("");
  select.hidden = false;
  select.disabled = available.length === 0;
}

function kdResetAo() {
  kdState.aoRequestId += 1;
  const select = kd$("kdAo");
  select.innerHTML = "";
  select.value = "";
  select.hidden = true;
  select.disabled = true;
  kdUpdateAdd();
}

function kdResetStreet() {
  kdState.streetRequestId += 1;
  kdState.street = "";
  const select = kd$("kdStreet");
  select.innerHTML = "";
  select.value = "";
  select.hidden = true;
  select.disabled = true;
  kd$("kdAoQuery").value = "";
  kd$("kdAoQuery").disabled = true;
  kdResetAo();
}

async function kdSearchStreets() {
  const query = kd$("kdStreetQuery").value.trim();
  if (query.length < 2) { kdNotice("kdSearchStatus", "Для пошуку вулиці — щонайменше 2 літери", true); return; }
  kdResetStreet();
  const requestId = kdState.streetRequestId;
  kdNotice("kdSearchStatus", "Шукаємо вулицю…");
  try {
    const data = await kdAPI(`/api/kd/dtek/streets?search=${encodeURIComponent(query)}`);
    if (requestId !== kdState.streetRequestId) return;
    const streets = data.streets || [];
    if (!streets.length) {
      kdNotice("kdSearchStatus", "Вулицю не знайдено — уточніть назву", true);
      kd$("kdStreet").hidden = true;
      return;
    }
    kdFillOptions(kd$("kdStreet"), streets, kdStreetLabel, (item) => item.id != null ? String(item.id) : kdStreetLabel(item));
    if (kd$("kdStreet").options.length === 2) {
      kd$("kdStreet").value = kd$("kdStreet").options[1].value;
      kdOnStreetChosen();
    } else {
      kdNotice("kdSearchStatus", `Знайдено вулиць: ${streets.length} — оберіть потрібну`);
    }
  } catch (error) {
    if (requestId !== kdState.streetRequestId) return;
    kdNotice("kdSearchStatus", error.message, true);
  }
}

function kdOnStreetChosen() {
  const select = kd$("kdStreet");
  // Для каталогу будинків сервер чекає ID вулиці (валідує як ціле число),
  // а не її назву — як у застосунку (AddressSearchViewModel.getHouses).
  kdState.street = select.value || "";
  kd$("kdAoQuery").disabled = !kdState.street;
  kd$("kdAoQuery").value = "";
  kdResetAo();
  if (kdState.street) kd$("kdAoQuery").focus();
}

async function kdSearchAos() {
  const query = kd$("kdAoQuery").value.trim();
  if (!kdState.street) { kdNotice("kdSearchStatus", "Спочатку оберіть вулицю", true); return; }
  if (!query) { kdNotice("kdSearchStatus", "Введіть номер будинку", true); return; }
  kdResetAo();
  const requestId = kdState.aoRequestId;
  const street = kdState.street;
  kdNotice("kdSearchStatus", "Шукаємо будинок…");
  try {
    const data = await kdAPI(`/api/kd/dtek/aos?street=${encodeURIComponent(street)}&search=${encodeURIComponent(query)}`);
    if (requestId !== kdState.aoRequestId) return;
    const aos = data.aos || [];
    if (!aos.length) {
      kdNotice("kdSearchStatus", "Будинок не знайдено — перевірте номер", true);
      kd$("kdAo").hidden = true;
      kdUpdateAdd();
      return;
    }
    kdNotice("kdSearchStatus", "");
    kdFillOptions(kd$("kdAo"), aos, kdAoLabel, kdAoValue);
    if (kd$("kdAo").options.length === 2) {
      kd$("kdAo").value = kd$("kdAo").options[1].value;
    }
    kdUpdateAdd();
  } catch (error) {
    if (requestId !== kdState.aoRequestId) return;
    kdNotice("kdSearchStatus", error.message, true);
  }
}

function kdUpdateAdd() {
  kd$("kdAdd").disabled = kdState.submitting || !kdState.street || kd$("kdAo").hidden || kd$("kdAo").disabled || !kd$("kdAo").value;
}

async function kdAddSubscription() {
  kdUpdateAdd();
  if (kd$("kdAdd").disabled) return;
  const ao = kd$("kdAo").value;
  kdState.submitting = true;
  kdUpdateAdd();
  try {
    const sub = await kdPost("/api/kd/subscriptions", {
      ao, premise: "", label: kd$("kdLabel").value.trim(),
    });
    if (sub.id != null && sub.notifications) {
      kdState.notifications[sub.id] = {
        enabled: !!sub.notifications.enabled, at_night: !!sub.notifications.at_night,
      };
      writeJSON("kd_notifs", kdState.notifications);
    }
    kdToast(`Адресу додано: ${kdSubTitle(sub)}`);
    kd$("kdSearchForm").reset();
    kdResetStreet();
    await Promise.allSettled([kdLoadSubs(), kdLoadStatus()]);
  } catch (error) {
    kdNotice("kdSearchStatus", error.message, true);
  } finally {
    kdState.submitting = false;
    kdUpdateAdd();
  }
}

/* ---------- push-стрічка ---------- */

function kdMergePushes(pushes) {
  const byId = new Map(kdState.pushes.map((push) => [Number(push.id), push]));
  for (const push of pushes) {
    const id = Number(push.id);
    if (Number.isSafeInteger(id) && id > 0) byId.set(id, push);
  }
  kdState.pushes = [...byId.values()].sort((a, b) => Number(b.id) - Number(a.id)).slice(0, 50);
  kdState.topPushId = kdState.pushes.reduce((max, push) => Math.max(max, Number(push.id)), kdState.topPushId);
}

function kdRenderPushes() {
  kd$("kdPushesEmpty").hidden = kdState.pushes.length > 0;
  kd$("kdPushes").innerHTML = kdState.pushes.map(kdPushHTML).join("");
}

async function kdLoadPushes() {
  if (kdState.adminSessionEnded) return false;
  if (kdState.pushesRequest) return kdState.pushesRequest;
  const request = (async () => {
    try {
      const data = await kdAPI("/api/kd/pushes?limit=50", { timeoutMs: 15000 });
      if (kdState.adminSessionEnded) return false;
      kdMergePushes(data.pushes || []);
      kdRenderPushes();
      kdNotice("kdPushesStatus", "");
      return true;
    } catch (error) {
      if (!kdState.adminSessionEnded) kdNotice("kdPushesStatus", `Сповіщення: ${error.message}`, true);
      return false;
    }
  })();
  kdState.pushesRequest = request;
  try {
    return await request;
  } finally {
    if (kdState.pushesRequest === request) kdState.pushesRequest = null;
  }
}

function kdAppendPush(push) {
  const id = Number(push?.id);
  if (!Number.isSafeInteger(id) || id <= kdState.topPushId) return false;
  kdMergePushes([push]);
  kdRenderPushes();
  const list = kd$("kdPushes");
  list.firstElementChild?.classList.add("is-fresh");
  return true;
}

/* Закритий потік відкриваємо знову з паузою, що росте вдвічі: 5 с, 10 с … до 60 с. */
const KD_STREAM_RETRY_MIN = 5000;
const KD_STREAM_RETRY_MAX = 60000;
const KD_STREAM_CONNECT_TIMEOUT = 20000;
const KD_STREAM_HEARTBEAT_TIMEOUT = 45000;
const KD_HISTORY_REFRESH_INTERVAL = 30000;

function kdScheduleHistoryFallback() {
  if (kdState.adminSessionEnded || kdState.streamStopped || !kdState.streamLost || kdState.fallbackTimer != null) return;
  kdState.fallbackTimer = setTimeout(async () => {
    kdState.fallbackTimer = null;
    const [loaded] = await Promise.all([kdLoadPushes(), kdLoadStatus()]);
    if (kdState.adminSessionEnded || kdState.streamStopped || !kdState.streamLost) return;
    kdSetLive(loaded ? "" : "is-err", loaded
      ? "оновлення кожні 30 с; потік відновлюється" : "історія недоступна, повтор…");
    kdScheduleHistoryFallback();
  }, KD_HISTORY_REFRESH_INTERVAL);
}

function kdWatchStream(source, timeout) {
  clearTimeout(kdState.streamWatchdog);
  kdState.streamWatchdog = setTimeout(() => {
    if (kdState.stream !== source) return;
    kdState.streamWatchdog = null;
    source.close();
    kdState.stream = null;
    kdState.streamLost = true;
    kdStreamClosed();
  }, timeout);
}

/* Закриває потік і скасовує відкладений повтор; події закритого потоку далі ігноруються. */
function kdStopStream({ keepFallback = false } = {}) {
  clearTimeout(kdState.streamTimer);
  kdState.streamTimer = null;
  clearTimeout(kdState.streamWatchdog);
  kdState.streamWatchdog = null;
  kdState.stream?.close?.();
  kdState.stream = null;
  if (!keepFallback) {
    kdState.streamStopped = true;
    clearTimeout(kdState.fallbackTimer);
    kdState.fallbackTimer = null;
  }
}

function kdConnectStream() {
  kdStopStream({ keepFallback: true }); // потік завжди один
  if (kdState.adminSessionEnded) return;
  kdState.streamStopped = false;
  if (typeof EventSource === "undefined") {
    kdState.streamLost = true;
    kdSetLive("", "оновлення кожні 30 с");
    kdScheduleHistoryFallback();
    return;
  }
  kdSetLive("is-load", kdState.streamLost ? "відновлення потоку…" : "з’єднання…");
  let source;
  try { source = new EventSource(`${kdBase}/api/kd/stream`); }
  catch {
    kdState.streamLost = true;
    kdStreamClosed();
    return;
  }
  kdState.stream = source;
  kdWatchStream(source, KD_STREAM_CONNECT_TIMEOUT);
  let receiving = false;
  const heartbeat = () => {
    if (kdState.stream !== source) return;
    kdWatchStream(source, KD_STREAM_HEARTBEAT_TIMEOUT);
    if (receiving) return;
    receiving = true;
    // Після обриву оновлюємо й стан: поки потоку не було, він міг змінитися.
    const recovered = kdState.streamLost;
    kdState.streamLost = false;
    kdState.streamDelay = 0;
    clearTimeout(kdState.fallbackTimer);
    kdState.fallbackTimer = null;
    kdSetLive("is-ok", "живий потік під’єднано");
    kdLoadPushes();
    if (recovered) kdLoadStatus();
  };
  source.onopen = () => {
    if (kdState.stream !== source) return;
    // Заголовки HTTP ще не доводять, що проксі передає тіло потоку.
    receiving = false;
    kdSetLive("is-load", "очікування потоку…");
    kdWatchStream(source, KD_STREAM_CONNECT_TIMEOUT);
  };
  source.onerror = () => {
    if (kdState.stream !== source) return;
    receiving = false;
    const wasLost = kdState.streamLost;
    kdState.streamLost = true;
    kdScheduleHistoryFallback();
    // Поки потік не закрито (readyState 0, CONNECTING), браузер перепід’єднується сам.
    if (source.readyState !== 2) {
      if (!wasLost) kdWatchStream(source, KD_STREAM_CONNECT_TIMEOUT);
      kdSetLive("is-err", "перепід’єднання…");
      return;
    }
    clearTimeout(kdState.streamWatchdog);
    kdState.streamWatchdog = null;
    source.close();
    kdState.stream = null;
    kdStreamClosed();
  };
  source.addEventListener("ready", heartbeat);
  source.addEventListener("heartbeat", heartbeat);
  source.onmessage = (event) => {
    if (kdState.stream !== source) return;
    heartbeat();
    let push = null;
    try { push = JSON.parse(event.data); } catch { return; }
    if (!kdAppendPush(push)) return;
    kdToast(`Новий push: ${kdKindMeta(push.kind).label}`);
    kdLoadStatus();
  };
}

/* Закритий потік (readyState 2, CLOSED) браузер сам не відновлює: так буває після 401,
   коли сесія адмінки завершилася, або коли сервер чи проксі відповіли помилкою.
   Перевірка стану через kdAPI при 401 адмінки відкриє форму входу; інакше — повтор. */
async function kdStreamClosed() {
  kdSetLive("is-err", "потік зупинено");
  kdScheduleHistoryFallback();
  await kdLoadStatus();
  // Сторінка йде на форму входу або потік уже відкрито знову.
  if (kdState.adminSessionEnded || kdState.streamStopped || kdState.stream || kdState.streamTimer != null) return;
  const delay = kdState.streamDelay
    ? Math.min(kdState.streamDelay * 2, KD_STREAM_RETRY_MAX) : KD_STREAM_RETRY_MIN;
  kdState.streamDelay = delay;
  kdSetLive("is-err", "з’єднання втрачено, повтор…");
  kdState.streamTimer = setTimeout(kdConnectStream, delay);
}

function kdSetLive(dotClass, text) {
  kd$("kdLive").querySelector(".status-dot").className = `status-dot ${dotClass}`.trim();
  kd$("kdLiveText").textContent = text;
}

/* ---------- ініціалізація ---------- */

/* «Вийти» з адмінки (не з акаунта Київ Digital — то kdLogout): спільний adminLogout
   із common.js; помилку показуємо тостом цієї сторінки. Потік закриваємо заздалегідь:
   його обрив під час переходу (вже без сесії) відкрив би форму входу замість публічної
   сторінки. Якщо вийти не вдалося, сесія ще дійсна — потік відновлюємо. */
function kdAdminLogout() {
  if (kd$("adminLogout").disabled) return false;
  kdStopStream();
  return adminLogout((message) => {
    kdToast(message, true);
    kdConnectStream();
  });
}

document.addEventListener("DOMContentLoaded", () => {
  initThemeToggle(kd$("themeToggle"));
  kd$("adminLogout").addEventListener("click", kdAdminLogout);

  kd$("kdAuthForm").addEventListener("submit", (event) => {
    event.preventDefault();
    kdSendCode();
  });
  kd$("kdCode").addEventListener("keydown", (event) => {
    if (event.key === "Enter") { event.preventDefault(); kdVerifyCode(); }
  });
  kd$("kdVerify").addEventListener("click", kdVerifyCode);
  kd$("kdCaptchaReload").addEventListener("click", () => {
    if (!kdState.submitting && kdState.captcha?.siteKey) kdRenderCaptcha(kdState.captcha);
  });
  kd$("kdCaptchaSubmit").addEventListener("click", kdSubmitCaptchaToken);
  kd$("kdPhone").addEventListener("input", kdResetPhoneAuth);
  kd$("kdLogout").addEventListener("click", kdLogout);

  kd$("kdStreetQuery").addEventListener("keydown", (event) => {
    if (event.key === "Enter") { event.preventDefault(); kdSearchStreets(); }
  });
  kd$("kdStreetQuery").addEventListener("input", kdResetStreet);
  kd$("kdStreet").addEventListener("change", kdOnStreetChosen);
  kd$("kdAoQuery").addEventListener("keydown", (event) => {
    if (event.key === "Enter") { event.preventDefault(); kdSearchAos(); }
  });
  kd$("kdAoQuery").addEventListener("input", kdResetAo);
  kd$("kdAo").addEventListener("change", kdUpdateAdd);
  kd$("kdSearchForm").addEventListener("submit", (event) => {
    event.preventDefault();
    if (!kd$("kdAo").value) kdSearchAos(); else kdAddSubscription();
  });
  kd$("kdAdd").addEventListener("click", (event) => {
    event.preventDefault();
    if (kd$("kdAo").value) kdAddSubscription();
  });

  kd$("kdSubsList").addEventListener("change", (event) => {
    const row = event.target.closest(".kd-sub");
    if (row && event.target.dataset.role) kdSaveNotifications(row);
  });
  kd$("kdSubsList").addEventListener("click", (event) => {
    if (event.target.matches(".kd-sub__remove")) kdRemoveSub(event.target.closest(".kd-sub"));
  });
  kd$("kdSubsReload").addEventListener("click", kdLoadSubs);

  // Історія читається з локальної бази незалежно від стану облікового запису чи SSE.
  kdLoadPushes();
  kdLoadStatus();
  kdConnectStream();
});
