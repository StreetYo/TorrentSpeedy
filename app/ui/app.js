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
  for (const id of ["setup", "qb", "home", "servers", "choice", "loader", "install"]) $(id).hidden = id !== name;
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

/** Обновляет строки списка на месте, чтобы опрос не сбивал фокус и нажатия. */
function fill(list, template, items, key, draw) {
  const old = new Map([...list.children].map((row) => [row.dataset.key, row]));
  const rows = items.map((item) => {
    const row = old.get(key(item)) ?? $(template).content.firstElementChild.cloneNode(true);
    row.dataset.key = key(item);
    draw(row, item);
    return row;
  });
  const same = rows.length === list.children.length && rows.every((r, i) => r === list.children[i]);
  if (!same) list.replaceChildren(...rows);
}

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

/** Друг или сервер на главном экране. */
function drawPeer(row, peer, name, [state, text], open) {
  const v = speed(peer, performance.now());
  row.querySelector("button").onclick = open;
  row.querySelector(".dot").className = `dot ${state}`;
  row.querySelector("b").textContent = name;
  const total = peer.down + peer.up >= 1e5 ? `\nПолучено ${size(peer.down)}, отдано ${size(peer.up)}` : "";
  row.querySelector("small").textContent = text + total;
  const lines = [];
  if (v.vd > 1000) lines.push(`↓ ${size(v.vd)}/с`);
  if (v.vu > 1000) lines.push(`↑ ${size(v.vu)}/с`);
  row.querySelector(".speed").textContent = peer.online ? lines.join("\n") : "";
}

function drawFriends({ friends, loaders }) {
  fill($("list"), "row", friends, (f) => f.id, (row, f) =>
    drawPeer(row, f, f.name, friendText(f), () => openFriend(f.id)));
  fill($("loaders"), "row", loaders, (l) => l.id, (row, l) =>
    drawPeer(row, l, l.host, loaderText(l), () => openLoader(l.id)));
  $("empty").hidden = friends.length > 0;
  $("loaders-title").hidden = !loaders.length;
}

function loaderText(l) {
  const from = l.from === null ? "" : `Владелец: ${l.from}. `;
  if (!view.running) return ["", `${from}Проверю, когда включите`];
  if (!l.online) return l.denied ? ["bad", "Сервер вас больше не пускает"] : ["", `${from}Не в сети`];
  const jobs = l.report?.jobs ?? [];
  const going = jobs.filter((j) => j.state !== "ready" && !j.error).length;
  return ["ok", from + (going ? `Качает ${count(going, "раздачу", "раздачи", "раздач")}`
    : jobs.length ? `Скачано ${count(jobs.length, "раздача", "раздачи", "раздач")}` : "Готов качать")];
}

/** Пока клиент открывается, повторно запускать его не предлагаем. */
let launchedAt = -Infinity;
function drawClient(c, running) {
  const starting = c.can_launch && performance.now() - launchedAt < START_LIMIT;
  $("client-launch").hidden = !c.can_launch || starting;
  $("client-name").textContent = CLIENTS[c.kind];
  let state = "", text = "Проверю, когда включите";
  if (starting) [state, text] = ["wait", `Запускаю ${CLIENTS[c.kind]}…`];
  else if (c.can_launch) [state, text] = ["bad", "Не запущен"];
  else if (running && c.error) [state, text] = ["bad", capital(c.error)];
  else if (running) {
    state = "ok";
    text = c.torrents
      ? `Готово к обмену: ${count(c.torrents, "раздача", "раздачи", "раздач")}`
      : "Нет активных раздач. С закрытых трекеров не считаются";
  }
  $("client").querySelector(".dot").className = `dot ${state}`;
  $("client-text").textContent = text;
}

function choiceText({ only_chosen, running, client }) {
  if (!only_chosen) return "Все раздачи";
  if (!running || client.active === null) return "Только выбранные раздачи";
  return client.active ? `Только выбранные: ${client.active} из ${client.torrents}` : "Ничего не выбрано, обмена с друзьями не будет";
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
  $("choice-text").textContent = choiceText(view);
  drawFriends(view);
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
  if (screen === "choice") drawChoice();
  if (screen === "loader") drawLoader();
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
$("client-change").onclick = () => openSetup();
$("client-launch").onclick = async (e) => {
  await run(e.currentTarget, null, async () => {
    await invoke("launch_client");
    launchedAt = performance.now();
  });
  drawClient(view.client, view.running);
};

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
const ownLoader = (host) => view.loaders.find((l) => l.from === null && l.host === host);
function openServer(host) {
  server = host;
  $("server-loader").textContent = ownLoader(host) ? "Кто может качать через сервер" : "Включить загрузку торрентов";
  $("server-loader").hidden = false;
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
    $("server-copy").hidden = $("server-loader").hidden = true;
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

$("server-loader").onclick = (e) => {
  $("server").close();
  const loader = ownLoader(server);
  loader ? openLoader(loader.id) : openInstall(e.currentTarget, server);
};

const INSTALL_PARTS = ["install-form", "install-confirm", "install-found", "install-setup", "install-progress", "install-done"];
function installPart(name) {
  for (const id of INSTALL_PARTS) $(id).hidden = id !== name;
}
const byKey = () => $("install-form").elements.auth.value === "key";
function drawAuth() {
  $("ssh-key-field").hidden = !byKey();
  $("ssh-key").required = byKey();
  $("ssh-password").required = !byKey();
  $("ssh-password-label").textContent = byKey() ? "Пароль ключа, если он есть" : "Пароль";
}
$("install-form").onchange = drawAuth;

let wanted = null; // имя сервера, к которому добавляют загрузку торрентов
let found = null; // что уже стоит на сервере
let fingerprint = "";

/** `host`: сервер уже работает, к нему добавляют загрузку торрентов. */
const openInstall = (button, host = null) => run(button, null, async () => {
  const keys = await invoke("ssh_keys");
  wanted = host;
  $("ssh-keys").replaceChildren(...keys.map((k) => new Option("", k)));
  $("ssh-key").value ||= keys[0] ?? "";
  $("install-error").textContent = "";
  drawAuth();
  installPart("install-form");
  show("install");
});
$("server-install").onclick = (e) => openInstall(e.currentTarget);
$("install-back").onclick = () => (forgetPassword(), openServers());
for (const b of document.querySelectorAll("[data-install-cancel]")) {
  b.onclick = () => ($("install-error").textContent = "", installPart("install-form"));
}
$("install-finish").onclick = () => {
  const loader = ownLoader(server);
  loader ? openLoader(loader.id) : openServers();
};

function forgetPassword() {
  $("ssh-password").value = "";
}

function sshAccess() {
  const password = $("ssh-password").value;
  const auth = byKey()
    ? { kind: "key", path: $("ssh-key").value.trim(), passphrase: password }
    : { kind: "password", password };
  return {
    server: { address: $("ssh-address").value, port: Number($("ssh-port").value), user: $("ssh-user").value, auth },
    fingerprint,
  };
}

/** Показывает ход работы, а при ошибке возвращает на шаг `back`. */
const work = (button, back, first, long, action) => run(button, "install-error", async () => {
  $("install-step").textContent = first;
  $("install-long").hidden = !long;
  installPart("install-progress");
  try {
    await action();
  } catch (error) {
    installPart(back);
    throw error;
  }
}).then(() => $("install-error").scrollIntoView({ block: "nearest" }));

$("install-form").onsubmit = (e) => {
  const button = submitter(e);
  run(button, "install-error", async () => {
    const key = await invoke("server_key", { address: $("ssh-address").value, port: Number($("ssh-port").value) });
    fingerprint = key.fingerprint;
    $("install-fingerprint").textContent = fingerprint;
    key.known ? lookAtServer(button) : installPart("install-confirm");
  });
};
$("install-trust").onclick = (e) => lookAtServer(e.currentTarget);

const lookAtServer = (button) => work(button, "install-form", "Смотрю, что уже есть на сервере…", false, async () => {
  found = await invoke("look_at_server", sshAccess());
  // Работающий сервер, к которому просили добавить загрузку: спрашивать не о чем.
  if (!found || (wanted === found.host && found.running && found.loader === "none")) openSetupPart(false);
  else openFound();
});

const LOADER_TEXT = {
  none: "Загрузка торрентов на нём не включена, её можно добавить потом.",
  stopped: "Загрузка торрентов установлена, но не работает. Её исправит переустановка.",
  mine: "Загрузка торрентов тоже подключится.",
  other: "",
};
function openFound() {
  const { host, running, loader } = found;
  $("found-host").textContent = host;
  $("found-text").textContent = running
    ? `Можно просто подключить его, на сервере ничего не изменится. ${LOADER_TEXT[loader]}`.trim()
    : "Но сейчас он не работает. Переустановите его: коды, которые вы отправили друзьям, останутся рабочими.";
  $("found-take").checked = false;
  $("found-loader").hidden = !running || loader !== "other";
  $("found-connect").hidden = !running;
  $("found-again").className = running ? "secondary" : "primary";
  installPart("install-found");
}
$("found-again").onclick = () => openSetupPart(true);

$("found-connect").onclick = (e) => work(e.currentTarget, "install-found", "Подключаюсь к серверу…", false, async () => {
  const args = { ...sshAccess(), takeLoader: $("found-take").checked, progress: progress() };
  await installed(await invoke("connect_server", args));
});

let again = false;
function openSetupPart(reinstall) {
  again = reinstall;
  $("ssh-host").value = found?.host ?? wanted ?? $("ssh-host").value;
  $("ssh-email").value = found?.email || $("ssh-email").value;
  $("ssh-loader").checked = Boolean(wanted) || (found?.loader ?? "none") !== "none";
  $("install-go").textContent = again ? "Переустановить" : "Установить";
  drawPlan();
  installPart("install-setup");
}
function drawPlan() {
  const loader = $("ssh-loader").checked;
  const plan = again
    ? "Программа пересоздаст контейнеры на сервере, связь через него прервётся на минуту. Если домен прежний, коды у друзей продолжат работать. Скачанное останется."
    : `Программа поставит Docker, если его нет, откроет порты ${loader ? "443, 7842 и 26910 и запустит два контейнера: для связи и для загрузки торрентов" : "443 и 7842 и запустит один контейнер"}. Остальное на сервере не изменится.`;
  const taken = loader && found?.loader === "other"
    ? " Загрузкой торрентов сейчас управляет другая копия TorrentSpeedy, она и её друзья потеряют к ней доступ." : "";
  $("install-plan").textContent = plan + taken;
}
$("ssh-loader").onchange = drawPlan;

function progress() {
  const channel = new Channel();
  channel.onmessage = (line) => { if (line) $("install-step").textContent = line; };
  return channel;
}

$("install-setup").onsubmit = (e) => work(submitter(e), "install-setup", "Подключаюсь к серверу…", true, async () => {
  const what = { host: $("ssh-host").value, email: $("ssh-email").value, loader: $("ssh-loader").checked, again };
  await installed(await invoke("install_server", { ...sshAccess(), what, progress: progress() }));
});

async function installed(host) {
  server = host;
  forgetPassword();
  $("install-host").textContent = server;
  await refresh();
  $("install-access").hidden = !ownLoader(server);
  installPart("install-done");
}
$("install-copy").onclick = (e) => run(e.currentTarget, null, () => copyServer(server));

// ---- выбор раздач ----

let torrents = null; // раздачи из клиента, null: ещё не спрашивали
let torrentsAt = 0;

/** Список раздач меняется редко, поэтому спрашиваем его реже, чем состояние. */
async function askTorrents(now) {
  if (!now && performance.now() - torrentsAt < 5000) return;
  torrentsAt = performance.now();
  torrents = await invoke("torrents").catch(() => null);
  torrents?.sort((a, b) => a.name.localeCompare(b.name));
  if (screen === "choice") drawChoice();
  if (screen === "loader") drawLoader();
}

const shortHash = (h) => `Раздача ${h.slice(0, 8)}`;
const ready = (t) => t.progress === null ? "" : t.progress === 1 ? "Скачано" : `Скачано ${Math.floor(t.progress * 100)}%`;

$("choice-open").onclick = () => {
  torrents = null;
  $("choice-error").textContent = "";
  show("choice");
  drawChoice();
  askTorrents(true);
};
$("choice-back").onclick = () => (show("home"), drawHome());

function drawChoice() {
  const { only_chosen: only, running, client } = view;
  const box = $("only-chosen");
  if (!box.disabled) box.checked = only;
  $("choice-all").hidden = only;
  $("choice-some").hidden = !only;
  if (!only) return;
  if (running) askTorrents();
  const all = running ? torrents ?? [] : [];
  fill($("choices"), "person-row", all, (t) => t.hash, (row, t) => {
    row.querySelector("b").textContent = t.name || shortHash(t.hash);
    row.querySelector("small").textContent = ready(t);
    const box = row.querySelector("input");
    if (!box.disabled) box.checked = t.chosen;
    box.onchange = () => {
      t.chosen = box.checked;
      choose(box, "choose_torrent", { hash: t.hash, on: t.chosen });
    };
  });
  $("choices-none").hidden = all.length > 0;
  $("choices-none").textContent = !running ? "Список появится, когда вы включите программу."
    : client.error ? capital(client.error)
    : torrents ? "Активных раздач нет. Закрытые трекеры сюда не попадают." : "Проверяю торрент-клиент…";
}

const choose = (box, command, args) =>
  run(box, "choice-error", () => invoke(command, args)).then(refresh).then(() => askTorrents(true));
$("only-chosen").onchange = (e) => choose(e.currentTarget, "only_chosen", { on: e.currentTarget.checked });

// ---- загрузка через сервер ----

let loaderId = "";

function openLoader(id) {
  loaderId = id;
  torrents = null;
  torrentsAt = 0;
  $("loader-error").textContent = "";
  show("loader");
  drawLoader();
}
$("loader-back").onclick = () => (show("home"), drawHome());

function jobText(j, own) {
  const names = (own ? j.by : []).map((id) => view.friends.find((f) => f.id === id)?.name ?? "вы");
  const who = names.length ? `Для кого: ${names.join(", ")}` : "";
  const percent = j.size ? Math.floor((j.done / j.size) * 100) : 0;
  const state = j.error ? capital(j.error)
    : j.state === "ready" ? `Скачано, ${size(j.size)}`
    : j.state === "meta" ? "Ищу описание раздачи"
    : j.state === "checking" ? "Проверяю файлы"
    : `${percent}% из ${size(j.size)}${j.down > 1000 ? `, ${size(j.down)}/с` : ""}`;
  return [state, who].filter(Boolean).join("\n");
}

function drawLoader() {
  const l = view.loaders.find((x) => x.id === loaderId);
  if (!l) {
    show("home");
    return drawHome();
  }
  const own = l.from === null;
  const { report } = l;
  $("loader-note").textContent = report
    ? `Сервер ${l.host} сам качает раздачу и передаёт её только тем, у кого есть доступ. Готовое хранит три дня. Свободно ${size(report.free)}.`
    : `${l.host}: ${loaderText(l)[1].toLowerCase()}`;
  const jobs = report?.jobs ?? [];
  fill($("jobs"), "action-row", jobs, (j) => j.hash, (row, j) => {
    row.querySelector("b").textContent = j.name || shortHash(j.hash);
    row.querySelector("small").textContent = jobText(j, own);
    const button = row.querySelector("button");
    button.textContent ||= "Убрать";
    button.onclick = () => {
      if (button.textContent === "Убрать") {
        button.textContent = "Точно убрать?";
        setTimeout(() => (button.textContent = "Убрать"), 4000);
        return;
      }
      act(button, "unload", { hash: j.hash });
    };
  });
  $("jobs-none").hidden = jobs.length > 0;

  if (report) askTorrents();
  const unfinished = (torrents ?? []).filter((t) => t.progress === null || t.progress < 1);
  const mine = unfinished.filter((t) => !jobs.some((j) => j.hash === t.hash && !j.error));
  fill($("torrents"), "action-row", report ? mine : [], (t) => t.hash, (row, t) => {
    row.querySelector("b").textContent = t.name || shortHash(t.hash);
    row.querySelector("small").textContent = t.progress === null ? "" : `У вас ${Math.floor(t.progress * 100)}%`;
    const button = row.querySelector("button");
    button.textContent = "Качать";
    button.onclick = () => act(button, "load_through", { hash: t.hash });
  });
  $("torrents-none").hidden = report && mine.length > 0;
  $("torrents-none").textContent = !report ? "Появятся, когда сервер будет на связи."
    : torrents ? "Качать нечего. Раздачи с закрытых трекеров сюда не попадают." : "Проверяю торрент-клиент…";

  $("access").hidden = !own;
  if (!own) return;
  fill($("people"), "person-row", view.friends, (f) => f.id, (row, f) => {
    const active = jobs.filter((j) => j.by.includes(f.id)).length;
    const box = row.querySelector("input");
    const on = l.allowed.includes(f.id);
    if (!box.disabled) box.checked = on;
    row.querySelector("b").textContent = f.name;
    row.querySelector("small").textContent = !on ? "Не может качать"
      : active ? `Может качать, на сервере ${count(active, "раздача", "раздачи", "раздач")}` : "Может качать";
    box.onchange = () => act(box, "set_access", { friend: f.id, on: box.checked });
  });
  $("people-none").hidden = view.friends.length > 0;
  $("access-note").textContent = l.applied
    ? "Новым друзьям доступ закрыт, пока вы его не откроете. Если закрыть, сервер сразу отключит друга и удалит то, что заказал только он."
    : "Изменения вступят в силу, когда сервер будет на связи.";
}

const act = (control, command, args) =>
  run(control, "loader-error", () => invoke(command, { loader: loaderId, ...args })).then(refresh);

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
