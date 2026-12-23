"use strict";
const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);
const CLIENTS = { qbittorrent: "qBittorrent", utorrent: "µTorrent", manual: "Другая программа" };

const plural = new Intl.PluralRules("ru");
const count = (n, one, few, many) => `${n} ${{ one, few }[plural.select(n)] ?? many}`;
const number = new Intl.NumberFormat("ru", { maximumFractionDigits: 1 });
function size(bytes) {
  const [div, unit] = bytes >= 1e9 ? [1e9, "ГБ"] : bytes >= 1e6 ? [1e6, "МБ"] : [1e3, "КБ"];
  return `${number.format(bytes / div)} ${unit}`;
}

const capital = (t) => (t.startsWith("qB") ? t : t.charAt(0).toUpperCase() + t.slice(1));

let view = null;
let screen = "";
let busy = false; // пока переключатель работает, опрос не должен его дёргать

function show(name) {
  screen = name;
  for (const id of ["setup", "qb", "home", "servers", "install"]) $(id).hidden = id !== name;
}

let toastTimer;
function toast(text) {
  $("toast").textContent = text;
  $("toast").classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $("toast").classList.remove("show"), 4500);
}

/** Блокирует кнопку на время запроса, ошибку пишет в указанное место или во всплывающую строку. */
async function run(button, errorId, action) {
  if (errorId) $(errorId).textContent = "";
  button.disabled = true;
  try {
    return await action();
  } catch (e) {
    const nice = capital(String(e));
    if (errorId) $(errorId).textContent = nice;
    else toast(nice);
  } finally {
    button.disabled = false;
  }
}
const submitter = (e) => (e.preventDefault(), e.submitter ?? e.target.querySelector(".primary"));

// ---- главный экран ----

const rows = new Map();
const speeds = new Map();

/** Скорость по двум соседним опросам, сглаженная, чтобы числа не прыгали. */
function speed(f, now) {
  const old = speeds.get(f.id);
  const next = { t: now, down: f.down, up: f.up, vd: 0, vu: 0 };
  if (old && now > old.t) {
    const rate = (a, b, v) => Math.max(0, ((a - b) / (now - old.t)) * 1000) * 0.4 + v * 0.6;
    next.vd = rate(f.down, old.down, old.vd);
    next.vu = rate(f.up, old.up, old.vu);
  }
  speeds.set(f.id, next);
  return next;
}

function friendText(f) {
  if (f.pending) return ["wait", "Ждёт, пока друг будет в сети"];
  if (!f.online && f.denied) return ["bad", "Удалил вас из друзей. Попросите новое приглашение"];
  if (!f.online) return ["", "Не в сети"];
  if (f.nobody_adds) return ["wait", "Есть общие раздачи, но обмен не начнётся: хотя бы одному из вас нужен qBittorrent"];
  const path = { direct: "В сети, напрямую", relay: "В сети, через сервер" }[f.path] ?? "Соединяюсь";
  return ["ok", `${path}. ${f.common ? `Общих раздач: ${f.common}` : "Общих раздач нет"}`];
}

function drawFriends(friends) {
  const now = performance.now();
  for (const [id, row] of rows) {
    if (!friends.some((f) => f.id === id)) {
      row.remove();
      rows.delete(id);
      speeds.delete(id);
    }
  }
  for (const f of friends) {
    let row = rows.get(f.id);
    if (!row) {
      row = $("row").content.firstElementChild.cloneNode(true);
      row.querySelector("button").onclick = () => openFriend(f.id);
      rows.set(f.id, row);
      $("list").append(row);
    }
    const [state, text] = friendText(f);
    const v = speed(f, now);
    row.querySelector(".dot").className = `dot ${state}`;
    row.querySelector("b").textContent = f.name;
    const total = f.down + f.up >= 1e5 ? `\nПолучено ${size(f.down)}, отдано ${size(f.up)}` : "";
    row.querySelector("small").textContent = text + total;
    row.querySelector("small").style.whiteSpace = "pre-line";
    const lines = [];
    if (v.vd > 1000) lines.push(`↓ ${size(v.vd)}/с`);
    if (v.vu > 1000) lines.push(`↑ ${size(v.vu)}/с`);
    row.querySelector(".speed").textContent = f.online ? lines.join("\n") : "";
  }
  $("empty").hidden = friends.length > 0;
}

function drawClient(c, running) {
  $("client-name").textContent = CLIENTS[c.kind];
  let state = "", text = "Проверю, когда включите";
  if (running && c.error) [state, text] = ["bad", capital(c.error)];
  else if (running) {
    state = "ok";
    text = c.torrents
      ? `Готово к обмену: ${count(c.torrents, "раздача", "раздачи", "раздач")}`
      : "Нет активных раздач. С закрытых трекеров не считаются";
  }
  $("client").querySelector(".dot").className = `dot ${state}`;
  $("client-text").textContent = text;
}

function drawHome() {
  const { running, friends, error } = view;
  drawUpdate();
  if (!busy) {
    document.body.classList.toggle("on", running);
    $("switch").setAttribute("aria-checked", running);
    $("hero-title").textContent = running ? "Включено" : "Выключено";
    const online = friends.filter((f) => f.online).length;
    $("hero-text").textContent = error ? capital(error)
      : !running ? "Друзья сейчас не могут подключиться к вам"
      : !friends.length ? "Осталось добавить друга"
      : `В сети ${online} из ${count(friends.length, "друга", "друзей", "друзей")}`;
  }
  drawClient(view.client, running);
  drawFriends(friends);
  const states = {
    connecting: "подключаюсь",
    own: "работает",
    fallback: "не отвечает, пока работают общие",
    denied: "не пускает, попросите новый код",
  };
  const { servers } = view;
  const name = servers.length > 1 ? `Свои серверы (${servers.length})` : `Сервер ${servers[0]}`;
  $("open-servers").textContent = !servers.length ? "Серверы: общие"
    : running ? `${name}: ${states[view.server_state]}` : name;
}

async function refresh() {
  try {
    view = await invoke("status");
  } catch (e) {
    toast(String(e));
    return;
  }
  view.notices.forEach(toast);
  if (!screen) view.client ? show("home") : await openSetup();
  if (screen === "home") drawHome();
}

function drawUpdate() {
  const { available, progress } = view.update;
  const going = progress !== null;
  $("update").hidden = !available && !going;
  $("update-go").hidden = going;
  $("update-text").textContent = !going ? `Вышла версия ${available}`
    : progress < 100 ? `Скачиваю обновление: ${progress}%` : "Устанавливаю, программа сейчас перезапустится";
}
$("update-go").onclick = (e) => run(e.currentTarget, null, () => invoke("install_update"));

$("switch").onclick = async () => {
  const on = !view.running;
  busy = true;
  $("switch").setAttribute("aria-checked", on);
  $("hero-text").textContent = on ? "Включаю…" : "Выключаю…";
  await run($("switch"), null, () => invoke("set_enabled", { on }));
  busy = false;
  await refresh();
};

// ---- настройка торрент-клиента ----

async function openSetup() {
  const found = await invoke("find_clients");
  const has = (kind) => found.some((f) => f.kind === kind);
  const notes = {
    qbittorrent: ["Найден. Программа настроит его сама.", "Не найден на этом компьютере"],
    utorrent: ["Найден. Настраивать ничего не нужно.", "Не найден на этом компьютере"],
  };
  for (const [kind, [yes, no]] of Object.entries(notes)) {
    const el = $(`choice-${kind}`);
    el.querySelector("input").disabled = !has(kind);
    el.querySelector("small").textContent = has(kind) ? yes : no;
  }
  const current = view.client;
  const kind = current?.kind ?? found[0]?.kind ?? "manual";
  const radio = $(`choice-${kind}`).querySelector("input");
  radio.checked = !radio.disabled;
  if (current?.kind === "manual") {
    $("manual-port").value = current.port;
    $("manual-links").value = current.hashes.join("\n");
  }
  $("setup-name").value = view.name || (await invoke("suggested_name"));
  $("setup-cancel").hidden = !current;
  $("setup-error").textContent = "";
  drawManual();
  show("setup");
}

const chosen = () => $("setup-form").elements.client.value;
function drawManual() {
  $("manual").hidden = chosen() !== "manual";
}
$("setup-form").onchange = drawManual;
$("setup-cancel").onclick = () => (show("home"), drawHome());
$("client").onclick = () => openSetup();

/** После первой настройки сразу включаемся: ради этого программу и ставили. */
async function finishSetup() {
  const first = !view.client;
  if (first) await invoke("set_enabled", { on: true });
  show("home");
  await refresh();
}

$("setup-form").onsubmit = (e) => run(submitter(e), "setup-error", async () => {
  if (!chosen()) throw "выберите программу";
  await invoke("set_name", { name: $("setup-name").value });
  if (chosen() === "qbittorrent") return connectQb();
  if (chosen() === "utorrent") await invoke("use_utorrent");
  else {
    const links = $("manual-links").value.split("\n").map((l) => l.trim()).filter(Boolean);
    const port = Number($("manual-port").value);
    if (!Number.isInteger(port) || port < 1 || port > 65535) throw "укажите порт от 1 до 65535";
    if (!links.length) throw "добавьте хотя бы одну magnet-ссылку";
    await invoke("use_manual", { port, links });
  }
  await finishSetup();
});

const QB_TEXT = {
  close: "Закройте qBittorrent: меню «Файл», затем «Выход».\n\nОстальное программа сделает сама: включит в нём управление с этого компьютера и запустит его снова. Ваши раздачи не изменятся.",
  starting: "Запускаю qBittorrent…",
};
const START_LIMIT = 45_000;
let qbRun = 0; // номер текущей попытки, старые циклы останавливаются сами

async function connectQb(password = null, reset = false) {
  const me = ++qbRun;
  let since = 0;
  show("qb");
  $("qb-error").textContent = "";
  $("qb-password").hidden = true;
  $("qb-wait").hidden = false;
  $("qb-text").textContent = "Проверяю qBittorrent…";
  try {
    while (me === qbRun) {
      const step = await invoke("connect_qbittorrent", { password, reset });
      if (me !== qbRun) return;
      if (step === "ready") return await finishSetup();
      if (step === "password") {
        $("qb-wait").hidden = true;
        $("qb-password").hidden = false;
        if (password) $("qb-error").textContent = "Пароль не подошёл";
        $("qb-pass").focus();
        return;
      }
      if (step === "starting") {
        reset = false; // настройки уже записаны, повторять не нужно
        since ||= performance.now();
        if (performance.now() - since > START_LIMIT) throw "qBittorrent не отвечает. Откройте его и попробуйте ещё раз";
      }
      $("qb-text").textContent = QB_TEXT[step];
      await new Promise((r) => setTimeout(r, 1000));
    }
  } catch (e) {
    if (me !== qbRun) return;
    $("qb-wait").hidden = true;
    $("qb-error").textContent = capital(String(e));
  }
}
$("qb-password").onsubmit = (e) => {
  submitter(e);
  const password = $("qb-pass").value;
  $("qb-pass").value = "";
  connectQb(password);
};
$("qb-reset").onclick = () => connectQb(null, true);
$("qb-back").onclick = () => (qbRun++, openSetup());

// ---- друзья ----

for (const d of document.querySelectorAll("dialog")) {
  for (const b of d.querySelectorAll("[data-close]")) b.onclick = () => d.close();
}

$("open-invite").onclick = (e) => run(e.currentTarget, null, async () => {
  $("invite-code").value = await invoke("invite");
  $("invite-error").textContent = "";
  $("invite").showModal();
  $("invite-copy").focus();
  refresh();
});
/** Буфер обмена доступен только окну в фокусе, тогда просим пользователя скопировать самого. */
async function copy(text, done) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    throw "не получилось скопировать, попробуйте ещё раз";
  }
  toast(done);
}
$("invite-copy").onclick = (e) => run(e.currentTarget, "invite-error", async () => {
  $("invite-code").select();
  await copy($("invite-code").value, "Код скопирован, отправьте его другу");
  $("invite").close();
});

$("open-join").onclick = $("server-add").onclick = () => {
  $("join-code").value = "";
  $("join-error").textContent = "";
  $("join").showModal();
};
$("join-form").onsubmit = (e) => run(submitter(e), "join-error", async () => {
  const server = await invoke("enter_code", { code: $("join-code").value });
  $("join").close();
  if (server) toast(`Сервер ${server} добавлен`);
  await refresh();
  if (screen === "servers") drawServers();
});

let opened = null;
function openFriend(id) {
  opened = view.friends.find((f) => f.id === id);
  $("friend-name").value = opened.name;
  $("friend-remove").textContent = "Удалить";
  $("friend").showModal();
}
$("friend-form").onsubmit = (e) => run(submitter(e), null, async () => {
  await invoke("rename_friend", { id: opened.id, name: $("friend-name").value });
  $("friend").close();
  await refresh();
});
$("friend-remove").onclick = (e) => {
  const button = e.currentTarget;
  if (button.textContent === "Удалить") {
    button.textContent = "Точно удалить?";
    return;
  }
  run(button, null, async () => {
    await invoke("remove_friend", { id: opened.id });
    $("friend").close();
    await refresh();
  });
};

// ---- серверы ----

const { Channel } = window.__TAURI__.core;

function openServers() {
  show("servers");
  drawServers();
}
$("open-servers").onclick = openServers;
$("servers-back").onclick = () => (show("home"), drawHome());

/** Проверяет каждый сервер отдельно: недоступный не задерживает остальные. */
function drawServers() {
  $("server-list").replaceChildren(...view.servers.map((host) => {
    const row = $("row").content.firstElementChild.cloneNode(true);
    const set = (state, text) => {
      row.querySelector(".dot").className = `dot ${state}`;
      row.querySelector("small").textContent = text;
    };
    row.querySelector("b").textContent = host;
    row.querySelector("button").onclick = () => openServer(host);
    set("wait", "Проверяю…");
    invoke("check_server", { host }).then(() => set("ok", "Работает"), (e) => set("bad", capital(String(e))));
    return row;
  }));
}

let server = "";
function openServer(host) {
  server = host;
  $("server-name").textContent = host;
  $("server-error").textContent = "";
  $("server-remove").textContent = "Удалить";
  $("server-copy").hidden = false;
  $("server").showModal();
}
const copyServer = async (host) => copy(await invoke("server_code", { host }), "Код сервера скопирован");
$("server-copy").onclick = (e) => run(e.currentTarget, "server-error", async () => {
  await copyServer(server);
  $("server").close();
});
$("server-remove").onclick = (e) => {
  const button = e.currentTarget;
  if (button.textContent === "Удалить") {
    button.textContent = "Точно удалить?";
    $("server-copy").hidden = true;
    $("server-error").textContent = "Друзья, с которыми вы связаны через него, могут отключиться. На самом VPS ничего не изменится";
    return;
  }
  run(button, "server-error", async () => {
    await invoke("remove_server", { host: server });
    $("server").close();
    await refresh();
    drawServers();
  });
};

function installPart(name) {
  for (const id of ["install-form", "install-confirm", "install-progress", "install-done"]) $(id).hidden = id !== name;
}
const byKey = () => $("install-form").elements.auth.value === "key";
function drawAuth() {
  $("ssh-key-field").hidden = !byKey();
  $("ssh-key").required = byKey();
  $("ssh-password").required = !byKey();
  $("ssh-password-label").textContent = byKey() ? "Пароль ключа, если он есть" : "Пароль";
}
$("install-form").onchange = drawAuth;

$("server-install").onclick = (e) => run(e.currentTarget, null, async () => {
  const keys = await invoke("ssh_keys");
  $("ssh-keys").replaceChildren(...keys.map((k) => new Option("", k)));
  $("ssh-key").value ||= keys[0] ?? "";
  $("install-error").textContent = "";
  drawAuth();
  installPart("install-form");
  show("install");
});
$("install-back").onclick = () => (forgetPassword(), openServers());
$("install-cancel").onclick = () => installPart("install-form");
$("install-finish").onclick = openServers;

function forgetPassword() {
  $("ssh-password").value = "";
}

let fingerprint = "";
$("install-form").onsubmit = (e) => run(submitter(e), "install-error", async () => {
  const key = await invoke("server_key", { address: $("ssh-address").value, port: Number($("ssh-port").value) });
  fingerprint = key.fingerprint;
  $("install-fingerprint").textContent = fingerprint;
  $("install-fingerprint-note").textContent = key.known
    ? "Сервер знакомый: его ключ уже записан на этом компьютере."
    : "С этого компьютера на этот сервер ещё не заходили. Отпечаток его ключа:";
  $("install-fingerprint").hidden = key.known;
  $("install-fingerprint").nextElementSibling.hidden = key.known;
  installPart("install-confirm");
});

$("install-go").onclick = (e) => run(e.currentTarget, "install-error", async () => {
  const password = $("ssh-password").value;
  const auth = byKey()
    ? { kind: "key", path: $("ssh-key").value.trim(), passphrase: password }
    : { kind: "password", password };
  const progress = new Channel();
  progress.onmessage = (line) => { if (line) $("install-step").textContent = line; };
  $("install-step").textContent = "Подключаюсь к серверу...";
  installPart("install-progress");
  try {
    server = await invoke("install_server", {
      server: { address: $("ssh-address").value, port: Number($("ssh-port").value), user: $("ssh-user").value, auth },
      fingerprint, host: $("ssh-host").value, email: $("ssh-email").value, progress,
    });
  } catch (error) {
    installPart("install-form");
    throw error;
  }
  forgetPassword();
  $("install-host").textContent = server;
  installPart("install-done");
  await refresh();
}).then(() => $("install-error").scrollIntoView({ block: "nearest" }));
$("install-copy").onclick = (e) => run(e.currentTarget, null, () => copyServer(server));

// ---- настройки ----

$("open-settings").onclick = (e) => run(e.currentTarget, null, async () => {
  $("settings-name").value = view.name;
  $("settings-error").textContent = "";
  $("settings-auto").checked = await invoke("autostart", { on: null });
  $("settings-update").checked = await invoke("auto_update", { on: null });
  $("settings-version").textContent = `Версия ${view.update.current}`;
  $("settings").showModal();
});
$("settings-form").onsubmit = (e) => run(submitter(e), "settings-error", async () => {
  await invoke("set_name", { name: $("settings-name").value });
  const on = $("settings-auto").checked;
  if (on !== (await invoke("autostart", { on: null }))) await invoke("autostart", { on });
  await invoke("auto_update", { on: $("settings-update").checked });
  $("settings").close();
  await refresh();
});
$("settings-check").onclick = (e) => run(e.currentTarget, "settings-error", async () => {
  const found = await invoke("check_update");
  if (!found) {
    $("settings-version").textContent = `Версия ${view.update.current}, последняя`;
    return;
  }
  $("settings").close();
  show("home");
  await refresh();
});
$("settings-report").onclick = (e) => run(e.currentTarget, "settings-error", async () => {
  await copy(await invoke("report"), "Отчёт скопирован, его можно вставить в сообщение");
  $("settings").close();
});

(async function loop() {
  await refresh();
  setTimeout(loop, 1000);
})();
