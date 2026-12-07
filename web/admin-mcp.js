"use strict";

const mcpState = { enabled: false, loaded: false, busy: false, tokenAccount: null };
const mcp$ = (id) => document.getElementById(id);

function mcpNode(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined && text !== null) node.textContent = String(text);
  if (className) node.className = className;
  return node;
}

function mcpNotice(text, error = false) {
  mcp$("mcpStatus").textContent = text || "";
  mcp$("mcpStatus").classList.toggle("is-error", Boolean(text && error));
}

function mcpSetBusy(busy) {
  mcpState.busy = busy;
  for (const element of document.querySelectorAll("[data-mcp-control]")) {
    element.disabled = busy || (!mcpState.loaded && !["mcpReload", "mcpLogout"].includes(element.id));
  }
  mcp$("mcpRows").setAttribute("aria-busy", String(busy));
  mcp$("mcpCreateForm").setAttribute("aria-busy", String(busy));
}

async function mcpRequest(path, options = {}) {
  const headers = { Accept: "application/json" };
  if (options.body !== undefined) headers["Content-Type"] = "application/json";
  const response = await fetch(path, { ...options, headers, credentials: "same-origin", cache: "no-store" });
  let data = null;
  try { data = await response.json(); } catch { /* Gateway error or an empty response. */ }
  if (response.status === 401) location.replace("/login?next=/mcp-admin");
  if (!response.ok) throw new Error(typeof data?.detail === "string" ? data.detail : `Помилка запиту (HTTP ${response.status})`);
  return data;
}

function mcpHideToken() {
  mcp$("mcpToken").value = "";
  mcp$("mcpSecretAccount").textContent = "";
  mcp$("mcpSecret").hidden = true;
  mcpState.tokenAccount = null;
}

function mcpShowToken(data) {
  if (typeof data?.token !== "string" || !data.token) throw new Error("Сервер не повернув токен. Оновіть токен облікового запису.");
  mcp$("mcpToken").value = data.token;
  mcp$("mcpSecretAccount").textContent = `Обліковий запис: ${data.account?.name || "MCP"}`;
  mcp$("mcpSecret").hidden = false;
  mcpState.tokenAccount = data.account?.id ?? null;
  mcp$("mcpToken").focus();
}

function mcpAccountPath(id) {
  return `/api/admin/mcp/accounts/${encodeURIComponent(String(id))}`;
}

function mcpAccountName(value) {
  const name = value.trim();
  if (!name || name.length > 100 || /[\x00-\x1f\x7f]/.test(name)) throw new Error("Назва має містити від 1 до 100 символів без керівних знаків.");
  return name;
}

function mcpAccessMode(value) {
  if (!["full", "assistant"].includes(value)) throw new Error("Оберіть коректний режим доступу MCP.");
  return value;
}

function mcpModeSelect(value, accountName) {
  const select = mcpNode("select", null, "input");
  for (const [mode, title] of [["full", "Повний доступ лише для читання"], ["assistant", "GPT-помічник (права користувача)"]]) {
    const option = mcpNode("option", title); option.value = mode; select.append(option);
  }
  select.value = mcpAccessMode(value);
  select.setAttribute("aria-label", `Режим доступу облікового запису ${accountName}`);
  select.setAttribute("data-mcp-control", "");
  return select;
}

function mcpRenderAccounts(accounts) {
  const rows = mcp$("mcpRows"); rows.replaceChildren();
  for (const account of accounts) {
    const row = mcpNode("tr");
    const identity = mcpNode("td");
    const label = mcpNode("label", null, "field");
    label.append(mcpNode("span", "Назва"));
    const name = mcpNode("input", null, "input"); name.value = account.name; name.maxLength = 100;
    name.setAttribute("aria-label", `Назва облікового запису ${account.name}`);
    name.setAttribute("data-mcp-control", "");
    label.append(name); identity.append(label);
    const modeLabel = mcpNode("label", null, "field mcp-access-field");
    modeLabel.append(mcpNode("span", "Режим доступу"));
    const currentMode = mcpAccessMode(account.access_mode ?? "full");
    const accessMode = mcpModeSelect(currentMode, account.name);
    modeLabel.append(accessMode); identity.append(modeLabel); row.append(identity);
    const activity = mcpNode("td");
    activity.append(mcpNode("span", account.last_used_at ? `Останній доступ: ${fmtTime(account.last_used_at)}` : "Ще не використовувався"));
    activity.append(mcpNode("small", `Створено: ${account.created_at ? fmtTime(account.created_at) : "—"}`));
    row.append(activity);
    const controls = mcpNode("td");
    controls.append(mcpNode("span", account.enabled ? "Увімкнений" : "Вимкнений", account.enabled ? "badge" : "muted"));
    const actions = mcpNode("div", null, "users-actions tg-actions");
    const addButton = (text, action, danger = false) => {
      const button = mcpNode("button", text, `btn btn--sm${danger ? " btn--danger" : ""}`);
      button.type = "button"; button.setAttribute("data-mcp-control", "");
      button.addEventListener("click", () => mcpMutate(action));
      actions.append(button);
    };
    addButton("Зберегти назву", async () => {
      const value = mcpAccountName(name.value);
      await mcpRequest(mcpAccountPath(account.id), { method: "PATCH", body: JSON.stringify({ name: value }) });
      return "Назву збережено.";
    });
    addButton("Зберегти доступ", async () => {
      const value = mcpAccessMode(accessMode.value);
      if (value === currentMode) return null;
      const effect = value === "full"
        ? "Токен отримає доступ до всіх дозволених MCP даних лише для читання, без обмежень окремого користувача."
        : "Кожен запит вимагатиме підписаного контексту користувача від сервера GPT-помічника й враховуватиме його права.";
      if (!window.confirm(`Змінити режим доступу для «${account.name}»? ${effect}`)) return null;
      await mcpRequest(mcpAccountPath(account.id), { method: "PATCH", body: JSON.stringify({ access_mode: value }) });
      return "Режим доступу збережено.";
    });
    addButton(account.enabled ? "Вимкнути" : "Увімкнути", async () => {
      await mcpRequest(mcpAccountPath(account.id), { method: "PATCH", body: JSON.stringify({ enabled: !account.enabled }) });
      return account.enabled ? "Доступ облікового запису вимкнено." : "Доступ облікового запису увімкнено.";
    });
    addButton("Новий токен", async () => {
      if (!window.confirm(`Створити новий токен для «${account.name}»? Попередній токен одразу перестане працювати.`)) return null;
      mcpShowToken(await mcpRequest(`${mcpAccountPath(account.id)}/token`, { method: "POST" }));
      return "Новий токен створено. Збережіть його зараз.";
    }, true);
    addButton("Видалити", async () => {
      if (!window.confirm(`Видалити обліковий запис «${account.name}»? Його токен перестане працювати.`)) return null;
      await mcpRequest(mcpAccountPath(account.id), { method: "DELETE" });
      if (mcpState.tokenAccount === account.id) mcpHideToken();
      return "Обліковий запис видалено.";
    }, true);
    controls.append(actions); row.append(controls); rows.append(row);
  }
  if (!accounts.length) {
    const row = mcpNode("tr");
    const cell = mcpNode("td", "Облікових записів ще немає. Створіть перший, щоб отримати токен MCP.", "muted");
    cell.colSpan = 3; row.append(cell); rows.append(row);
  }
}

async function mcpRefresh() {
  const data = await mcpRequest("/api/admin/mcp");
  if (!data || typeof data.enabled !== "boolean" || !Array.isArray(data.accounts)) throw new Error("Сервер повернув некоректні налаштування MCP.");
  mcpRenderServer(data.enabled); mcpState.loaded = true;
  const endpoint = typeof data.endpoint === "string" ? data.endpoint : "";
  mcp$("mcpEndpoint").value = endpoint || "Домен MCP не налаштовано для цього середовища";
  mcp$("mcpConfiguration").textContent = endpoint
    ? JSON.stringify({ mcpServers: { power: { type: "http", url: endpoint, headers: { Authorization: "Bearer <токен MCP>" } } } }, null, 2)
    : "Налаштуйте домен MCP під час розгортання цього середовища.";
  mcpRenderAccounts(data.accounts);
}

function mcpRenderServer(enabled) {
  mcpState.enabled = enabled;
  mcp$("mcpServerState").textContent = enabled ? "Увімкнено" : "Вимкнено";
  mcp$("mcpToggle").textContent = enabled ? "Вимкнути MCP" : "Увімкнути MCP";
}

async function mcpLoad() {
  if (mcpState.busy) return;
  mcpSetBusy(true); mcpNotice("Завантаження…");
  try { await mcpRefresh(); mcpNotice("Налаштування MCP оновлено."); }
  catch (error) { mcpNotice(error.message, true); }
  finally { mcpSetBusy(false); }
}

async function mcpMutate(action) {
  if (mcpState.busy || !mcpState.loaded) return;
  mcpSetBusy(true);
  try {
    const message = await action();
    if (message === null) return;
    mcpNotice(message);
    try { await mcpRefresh(); }
    catch (error) { mcpNotice(`${message} Не вдалося оновити список: ${error.message}`, true); }
  } catch (error) { mcpNotice(error.message, true); }
  finally { mcpSetBusy(false); }
}

async function mcpCopyToken() {
  const button = mcp$("mcpCopyToken");
  if (button.disabled || !mcp$("mcpToken").value) return;
  button.disabled = true;
  try {
    if (!navigator.clipboard?.writeText) throw new Error("clipboard unavailable");
    await navigator.clipboard.writeText(mcp$("mcpToken").value);
    mcpNotice("Токен скопійовано.");
  } catch {
    mcp$("mcpToken").focus(); mcp$("mcpToken").select();
    mcpNotice("Не вдалося скопіювати автоматично. Скопіюйте виділений токен вручну.", true);
  } finally { button.disabled = false; }
}

function mcpBoot() {
  initThemeToggle(mcp$("themeToggle"));
  mcp$("mcpReload").addEventListener("click", mcpLoad);
  mcp$("mcpToggle").addEventListener("click", () => mcpMutate(async () => {
    const enabled = !mcpState.enabled;
    await mcpRequest("/api/admin/mcp", { method: "PATCH", body: JSON.stringify({ enabled }) });
    mcpRenderServer(enabled);
    return enabled ? "MCP увімкнено." : "MCP вимкнено для всіх облікових записів.";
  }));
  mcp$("mcpCreateForm").addEventListener("submit", (event) => {
    event.preventDefault();
    return mcpMutate(async () => {
      const name = mcpAccountName(mcp$("mcpAccountName").value);
      const access_mode = mcpAccessMode(mcp$("mcpAccountAccessMode").value);
      const data = await mcpRequest("/api/admin/mcp/accounts", { method: "POST", body: JSON.stringify({ name, access_mode }) });
      mcp$("mcpAccountName").value = "";
      mcpShowToken(data);
      return "Обліковий запис створено. Збережіть його токен зараз.";
    });
  });
  mcp$("mcpCopyToken").addEventListener("click", mcpCopyToken);
  mcp$("mcpHideToken").addEventListener("click", mcpHideToken);
  mcp$("mcpLogout").addEventListener("click", async () => {
    if (mcpState.busy) return;
    mcpSetBusy(true);
    try { await mcpRequest("/api/admin/logout", { method: "POST" }); mcpHideToken(); location.replace("/login"); }
    catch (error) { mcpNotice(error.message, true); }
    finally { mcpSetBusy(false); }
  });
  window.addEventListener("pagehide", mcpHideToken);
  return mcpLoad();
}

document.addEventListener("DOMContentLoaded", mcpBoot);
