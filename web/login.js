/* Вхід адміністратора: перевірка сесії, форма пароля й повернення на сторінку адмінки.
   Спільні функції (тема, текст збою запиту) — у common.js. */
"use strict";

const loginState = { busy: false, locked: false, submitted: false };
const login$ = (id) => document.getElementById(id);
/* Типова підказка нейтральна; як задати пароль, пояснюємо лише серверу без пароля. */
const LOGIN_SETUP_HINT = "Задайте <code>POWER_ADMIN_PASSWORD</code> (щонайменше 8 символів) або дозвольте запис у файл пароля й перезапустіть сервіс; подробиці — у журналі сервісу.";

/* Сторінки адмінки, на які можна повернутися після входу. Не будь-яка адреса сайту:
   уже ввійденого адміністратора форма входу переводить туди одразу, і перехід
   на /api/… (напр. …/buildings?refresh=true) став би запитом «з цього ж сайту»
   в обхід захисту від запитів з інших сайтів. */
const LOGIN_NEXT_PAGES = new Set(["/admin", "/admin.html", "/client", "/client.html", "/kd", "/kd.html", "/users", "/users.html", "/mcp-admin", "/mcp-admin.html", "/docs", "/redoc"]);

/* Куди повернутися після входу: лише сторінка адмінки цього ж сайту (не сама форма входу).
   Тож ?next=//evil.com, https://evil.com чи javascript:… не стають відкритим перенаправленням.
   Повертаємо перевірену абсолютну адресу, а не рядок із її частин: у ?next=/.//evil.com
   шлях — «//evil.com», і браузер прочитав би його як інший сайт. */
function loginNextURL() {
  const fallback = new URL("/admin", location.origin).href;
  const next = new URLSearchParams(location.search).get("next");
  // Зворотну скісну риску браузер читає як «/», тож такі адреси не приймаємо зовсім.
  if (!next || next.includes("\\")) return fallback;
  let url;
  try { url = new URL(next, location.origin); } catch { return fallback; }
  if (url.origin !== location.origin || url.pathname.startsWith("//")) return fallback;
  if (!LOGIN_NEXT_PAGES.has(url.pathname)) return fallback;
  // Вкладку (#…) сервер не бачить, але браузер переносить її через 303 на сторінку входу.
  if (!url.hash && location.hash) url.hash = location.hash;
  return url.href;
}

function loginNotice(text, error = false) {
  const box = login$("loginStatus");
  box.textContent = text || "";
  box.classList.toggle("is-error", !!text && error);
}

function loginSetBusy(busy) {
  loginState.busy = busy;
  login$("loginSubmit").disabled = busy || loginState.locked;
  login$("loginSubmit").textContent = busy ? "Вхід…" : "Увійти";
  login$("loginForm").setAttribute("aria-busy", String(busy));
}

/* Без пароля на сервері увійти неможливо: форму вимикаємо, а власникові підказуємо, що робити.
   Поле пароля з autofocus вимкнено, тож фокус — на повідомлення (tabindex="-1" у розмітці). */
function loginLock(message) {
  loginState.locked = true;
  login$("loginPassword").disabled = true;
  login$("loginSubmit").disabled = true;
  loginNotice(message, true);
  login$("loginHint").innerHTML = LOGIN_SETUP_HINT;
  login$("loginStatus").focus();
}

async function loginRequest(path, options = {}) {
  const response = await fetch(path, { ...options, headers: { Accept: "application/json", ...options.headers } });
  let data = null;
  try { data = await response.json(); } catch { /* Відповідь не JSON. */ }
  return { response, data };
}

function loginDetail(data, fallback) {
  return typeof data?.detail === "string" && data.detail ? data.detail : fallback;
}

async function loginCheckSession() {
  try {
    const { response, data } = await loginRequest("/api/admin/session");
    if (!response.ok) throw new Error(loginDetail(data, `HTTP ${response.status}`));
    if (data?.authenticated) {
      loginNotice("Вхід уже виконано — переходимо…");
      location.replace(loginNextURL());
    } else if (data?.configured === false) {
      loginLock("Пароль адміністратора не налаштовано на сервері");
    }
  } catch (error) {
    // Форма лишається доступною: вхід може вдатися, щойно сервіс відповість.
    if (!loginState.submitted) loginNotice(`Не вдалося перевірити вхід: ${fetchErrorText(error)}`, true);
  }
}

async function loginSend(event) {
  event.preventDefault();
  if (loginState.busy || loginState.locked) return;
  const input = login$("loginPassword");
  if (!input.value) {
    loginNotice("Введіть пароль", true);
    input.focus();
    return;
  }
  loginState.submitted = true;
  loginSetBusy(true);
  loginNotice("");
  try {
    const { response, data } = await loginRequest("/api/admin/login", {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ password: input.value }),
    });
    if (response.ok) {
      loginNotice("Вхід виконано — переходимо…");
      location.replace(loginNextURL());
      return; // Кнопка лишається вимкненою до переходу.
    }
    if (response.status === 401) {
      input.value = "";
      loginNotice("Неправильний пароль", true);
    } else {
      // 429 — забагато спроб, 503 — пароль не налаштовано: пояснення дає сервер.
      loginNotice(loginDetail(data, `Не вдалося увійти (HTTP ${response.status})`), true);
    }
  } catch (error) {
    loginNotice(`Не вдалося увійти: ${fetchErrorText(error)}`, true);
  }
  loginSetBusy(false);
  // Натиснута кнопка була вимкнена на час запиту, і фокус з неї впав на <body>:
  // після будь-якої невдалої спроби повертаємо його в поле пароля.
  if (!loginState.locked) input.focus();
}

function loginBoot() {
  initThemeToggle(login$("themeToggle"));
  login$("loginForm").addEventListener("submit", loginSend);
  // У розмітці кнопка вимкнена: без цього обробника форма не надсилається.
  login$("loginSubmit").disabled = false;
  return loginCheckSession();
}

document.addEventListener("DOMContentLoaded", loginBoot);
