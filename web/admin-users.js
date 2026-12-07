"use strict";

const usersDefaults = { q: "", status: "all", subscriptions: "all", token: "all", sort: "created_at", direction: "desc" };
const usersState = { ...usersDefaults, offset: 0, limit: 20, total: 0, loading: false, requestId: 0, controller: null };
const users$ = (id) => document.getElementById(id);
let usersSearchTimer;

function usersHasFilters() {
  return Boolean(usersState.q || usersState.status !== "all" || usersState.subscriptions !== "all" || usersState.token !== "all");
}

function usersNode(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined && text !== null) node.textContent = String(text);
  if (className) node.className = className;
  return node;
}

function usersNotice(text, error = false) {
  users$("usersStatus").textContent = text || "";
  users$("usersStatus").classList.toggle("is-error", Boolean(text && error));
}

async function usersRequest(path, options = {}) {
  const headers = { Accept: "application/json" };
  if (options.body !== undefined) headers["Content-Type"] = "application/json";
  const response = await fetch(path, { ...options, headers, credentials: "same-origin", cache: "no-store" });
  let data = null;
  try { data = await response.json(); } catch { /* Non-JSON gateway error. */ }
  if (response.status === 401) location.replace("/login?next=/users");
  if (!response.ok) throw new Error(typeof data?.detail === "string" ? data.detail : `Помилка запиту (HTTP ${response.status})`);
  return data;
}

function usersAddressText(subscription) {
  const address = [subscription.settlement, subscription.street, buildingLabel(subscription.building)].filter(Boolean).join(", ");
  return `${subscription.label ? `${subscription.label} — ` : ""}${address}${subscription.enabled ? "" : " (призупинено)"}`;
}

function usersRender(rows) {
  const root = users$("usersRows"); root.replaceChildren();
  for (const user of rows) {
    const row = usersNode("tr");
    const identity = usersNode("td");
    identity.append(usersNode("strong", [user.first_name, user.last_name].filter(Boolean).join(" ") || "Без імені"));
    identity.append(usersNode("small", [user.username ? `@${user.username}` : "", `Telegram ID: ${user.telegram_id}`].filter(Boolean).join(" · ")));
    const details = usersNode("details");
    details.append(usersNode("summary", `Адреси: ${user.address_count}`));
    const list = usersNode("ul", null, "users-addresses");
    for (const subscription of user.subscriptions || []) {
      const item = usersNode("li", usersAddressText(subscription));
      item.append(usersNode("small", subscription.source_id)); list.append(item);
    }
    if (!list.children.length) list.append(usersNode("li", "Адрес ще немає."));
    details.append(list); identity.append(details); row.append(identity);
    const quota = usersNode("td");
    const quotaLabel = usersNode("label", null, "field");
    quotaLabel.append(usersNode("span", `Збережено: ${user.address_count}`));
    const input = usersNode("input", null, "input"); input.type = "number"; input.min = "0"; input.max = "1000"; input.step = "1"; input.value = user.address_limit;
    input.setAttribute("aria-label", `Ліміт адрес для Telegram ${user.telegram_id}`);
    quotaLabel.append(input); quota.append(quotaLabel); row.append(quota);
    const activity = usersNode("td");
    activity.append(usersNode("span", user.last_login_at ? fmtTime(user.last_login_at) : "Ще не входив"));
    activity.append(usersNode("small", `Створено: ${user.created_at ? fmtTime(user.created_at) : "—"}`));
    activity.append(usersNode("small", user.has_api_token ? "Токен API створено" : "Токен API відсутній"));
    row.append(activity);
    const controls = usersNode("td");
    controls.append(usersNode("span", user.enabled ? "Активний" : "Заблокований", user.enabled ? "badge" : "muted"));
    if (user.telegram_blocked_at) controls.append(usersNode("small", "Користувач заблокував бота в Telegram"));
    const actions = usersNode("div", null, "users-actions tg-actions");
    const buttons = [];
    const addButton = (label, action, danger = false) => {
      const button = usersNode("button", label, `btn btn--sm${danger ? " btn--danger" : ""}`); button.type = "button";
      button.addEventListener("click", async () => {
        if (button.disabled) return;
        for (const item of buttons) item.disabled = true;
        input.disabled = true;
        try { await action(); }
        catch (error) { usersNotice(error.message, true); }
        finally { for (const item of buttons) item.disabled = false; input.disabled = false; }
      });
      buttons.push(button); actions.append(button);
      return button;
    };
    addButton("Зберегти ліміт", async () => {
      const value = input.value.trim(); const limit = Number(value);
      if (!value || !Number.isInteger(limit) || limit < 0 || limit > 1000) throw new Error("Ліміт має бути цілим числом від 0 до 1000.");
      await usersRequest(`/api/admin/users/${user.id}`, { method: "PATCH", body: JSON.stringify({ address_limit: limit }) });
      await usersLoad();
    });
    addButton(user.enabled ? "Заблокувати" : "Розблокувати", async () => {
      if (user.enabled && !window.confirm(`Заблокувати користувача Telegram ${user.telegram_id}?`)) return;
      await usersRequest(`/api/admin/users/${user.id}`, { method: "PATCH", body: JSON.stringify({ enabled: !user.enabled }) });
      await usersLoad();
    }, user.enabled);
    const revoke = addButton("Відкликати токен", async () => {
      if (!window.confirm(`Відкликати токен API користувача Telegram ${user.telegram_id}?`)) return;
      await usersRequest(`/api/admin/users/${user.id}/token`, { method: "DELETE" });
      await usersLoad();
    }, true);
    revoke.disabled = !user.has_api_token;
    controls.append(actions); row.append(controls); root.append(row);
  }
  if (!rows.length) {
    const row = usersNode("tr");
    const message = usersHasFilters() ? "Користувачів не знайдено. Змініть пошуковий запит або скиньте фільтри." : "Користувачів поки немає. Вони з’являться після першого входу через Telegram.";
    const cell = usersNode("td", message, "muted"); cell.colSpan = 4; row.append(cell); root.append(row);
  }
}

async function usersLoad() {
  const requestId = ++usersState.requestId;
  usersState.controller?.abort();
  const controller = new AbortController(); usersState.controller = controller;
  const params = new URLSearchParams({ limit: usersState.limit, offset: usersState.offset });
  for (const key of Object.keys(usersDefaults)) {
    if (usersState[key] !== usersDefaults[key]) params.set(key, usersState[key]);
  }
  usersState.loading = true; users$("usersReload").disabled = true; users$("usersPrevious").disabled = true; users$("usersNext").disabled = true;
  users$("usersRows").setAttribute("aria-busy", "true");
  let loaded = false;
  usersNotice("Завантаження…");
  try {
    const data = await usersRequest(`/api/admin/users?${params}`, { signal: controller.signal });
    if (requestId !== usersState.requestId) return;
    usersState.total = data.total || 0;
    if (usersState.offset > 0 && usersState.offset >= usersState.total) {
      usersState.offset = Math.floor(Math.max(0, usersState.total - 1) / usersState.limit) * usersState.limit;
      return usersLoad();
    }
    usersRender(data.users || []);
    const start = usersState.total ? usersState.offset + 1 : 0;
    users$("usersPage").textContent = `${start}–${Math.min(usersState.offset + usersState.limit, usersState.total)} із ${usersState.total}`;
    usersNotice(`${usersHasFilters() ? "Знайдено користувачів" : "Користувачів"}: ${usersState.total}`);
    loaded = true;
  } catch (error) {
    if (requestId !== usersState.requestId) return;
    users$("usersRows").replaceChildren(); users$("usersPage").textContent = "";
    usersNotice(error.message, true);
  }
  finally {
    if (requestId === usersState.requestId) {
      usersState.loading = false; usersState.controller = null; users$("usersReload").disabled = false;
      users$("usersRows").setAttribute("aria-busy", "false");
      users$("usersPrevious").disabled = !loaded || usersState.offset === 0;
      users$("usersNext").disabled = !loaded || usersState.offset + usersState.limit >= usersState.total;
    }
  }
}

function usersApplyFilters() {
  clearTimeout(usersSearchTimer);
  usersState.q = users$("usersSearch").value.trim();
  usersState.status = users$("usersAccess").value || usersDefaults.status;
  usersState.subscriptions = users$("usersSubscriptions").value || usersDefaults.subscriptions;
  usersState.token = users$("usersToken").value || usersDefaults.token;
  usersState.sort = users$("usersSort").value || usersDefaults.sort;
  usersState.direction = users$("usersDirection").value || usersDefaults.direction;
  usersState.offset = 0;
  return usersLoad();
}

function usersResetFilters() {
  users$("usersSearch").value = usersDefaults.q;
  users$("usersAccess").value = usersDefaults.status;
  users$("usersSubscriptions").value = usersDefaults.subscriptions;
  users$("usersToken").value = usersDefaults.token;
  users$("usersSort").value = usersDefaults.sort;
  users$("usersDirection").value = usersDefaults.direction;
  return usersApplyFilters();
}

function usersBoot() {
  users$("usersFilters").addEventListener("submit", (event) => { event.preventDefault(); usersApplyFilters(); });
  users$("usersSearch").addEventListener("input", () => {
    clearTimeout(usersSearchTimer);
    usersSearchTimer = setTimeout(usersApplyFilters, 300);
  });
  for (const id of ["usersAccess", "usersSubscriptions", "usersToken", "usersSort", "usersDirection"]) users$(id).addEventListener("change", usersApplyFilters);
  users$("usersReset").addEventListener("click", usersResetFilters);
  users$("usersReload").addEventListener("click", usersLoad);
  users$("usersPrevious").addEventListener("click", () => { usersState.offset = Math.max(0, usersState.offset - usersState.limit); usersLoad(); });
  users$("usersNext").addEventListener("click", () => { usersState.offset += usersState.limit; usersLoad(); });
  users$("usersLogout").addEventListener("click", async () => {
    try { await usersRequest("/api/admin/logout", { method: "POST" }); location.replace("/login"); }
    catch (error) { usersNotice(error.message, true); }
  });
  usersLoad();
}

document.addEventListener("DOMContentLoaded", usersBoot);
