"use strict";
const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);
const CLIENTS = { qbittorrent: "qBittorrent", utorrent: "µTorrent", manual: "Другая программа" };

// ---- языки ----

let language = { code: "ru", all: [], texts: {} };
const find = (key) => language.texts[key] ?? key;
const put = (text, args) => text.replace(/\{(\w+)\}/g, (_, name) => args[name]);

/** Перевод на язык программы. Ключ: сам русский текст, поэтому здесь он всегда пишется целиком. */
const tr = (key, args = {}) => put(find(key), args);

const FORMS = ["zero", "one", "two", "few", "many", "other"];
/** То же для текста с числом. Формы записаны через «|» в порядке `FORMS`, лишние пропущены. */
function count(n, key, args = {}) {
  const rules = new Intl.PluralRules(language.code);
  const used = FORMS.filter((f) => rules.resolvedOptions().pluralCategories.includes(f));
  const forms = find(key).split("|");
  return put(forms[used.indexOf(rules.select(n))] ?? forms.at(-1), { n, ...args });
}

/** Переводит разметку: в `index.html` лежат русские тексты. */
function translatePage() {
  document.documentElement.lang = language.code;
  // Содержимое `template` в сам документ не входит, его обходим отдельно.
  for (const root of [document.body, ...[...document.querySelectorAll("template")].map((t) => t.content)]) {
    const texts = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    while (texts.nextNode()) {
      const node = texts.currentNode;
      const key = node.data.trim();
      if (key) node.data = node.data.replace(key, () => tr(key));
    }
  }
  for (const el of document.querySelectorAll("[aria-label]")) el.ariaLabel = tr(el.ariaLabel);
  for (const id of ["setup-lang", "settings-lang"]) {
    $(id).replaceChildren(...language.all.map(([code, name]) => new Option(name, code)));
    $(id).value = language.code;
  }
}

/** Проще всего показать всё на новом языке, открыв страницу заново. */
async function changeLanguage(code) {
  await invoke("language", { new: code });
  location.reload();
}

function size(bytes) {
  const n = (div) => ({ n: new Intl.NumberFormat(language.code, { maximumFractionDigits: 1 }).format(bytes / div) });
  return bytes >= 1e9 ? tr("{n} ГБ", n(1e9)) : bytes >= 1e6 ? tr("{n} МБ", n(1e6)) : tr("{n} КБ", n(1e3));
}
const perSecond = (bytes) => tr("{size}/с", { size: size(bytes) });

const capital = (t) => (/^(qB|µT)/.test(t) ? t : t.charAt(0).toUpperCase() + t.slice(1));

let view = null;
let screen = "";
let busy = false; // пока переключатель работает, опрос не должен его дёргать

function show(name) {
  screen = name;
  for (const id of ["setup", "qb", "home", "install"]) $(id).hidden = id !== name;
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

// ---- списки ----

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

/** Меньше этого проходит и без обмена, показывать нечего. */
const NOTHING = 1e5;
const passed = ({ down, up }) => down + up < NOTHING ? ""
  : tr("Получено {down}, отдано {up}", { down: size(down), up: size(up) });
const lines = (...all) => all.filter(Boolean).join("\n");

// ---- раздачи ----

let torrents = null; // раздачи из клиента, null: ещё не спрашивали или клиент закрыт
let torrentsAt = -Infinity;

/** Клиент отвечает не мгновенно, поэтому спрашиваем его реже, чем состояние. */
async function askTorrents(now) {
  if (!now && performance.now() - torrentsAt < 2000) return;
  torrentsAt = performance.now();
  torrents = await invoke("torrents").catch(() => null);
  torrents?.list.sort((a, b) => a.name.localeCompare(b.name));
  for (const t of torrents?.list ?? []) {
    for (const s of t.by) s.now = speed({ ...s, id: [t.hash, s.server, s.name].join(" ") }, torrentsAt);
  }
}

const shortHash = (h) => tr("Раздача {hash}", { hash: h.slice(0, 8) });
const unfinished = (t) => t.progress === null || t.progress < 1;
const isMe = (id) => !view.friends.some((f) => f.id === id);

function duration(seconds) {
  const [d, h, m] = [Math.floor(seconds / 86400), Math.floor(seconds / 3600) % 24, Math.floor(seconds / 60) % 60];
  return d ? tr("{d} дн. {h} ч", { d, h }) : h ? tr("{h} ч {m} мин", { h, m }) : m ? tr("{m} мин", { m }) : tr("меньше минуты");
}

/** Кто сколько передал: серверы, друзья и все остальные участники раздачи. */
function parts(t) {
  const sum = (key, server) => t.by.filter((s) => s.server === server).reduce((n, s) => n + s[key], 0);
  const [server, friend] = [sum("down", true), sum("down", false)];
  const rest = (all, key) => Math.max(0, (all ?? 0) - t.by.reduce((n, s) => n + s[key], 0));
  const now = t.by.reduce((n, s) => n + s.now.vd, 0);
  return { server, friend, other: rest(t.down, "down"), up: rest(t.up, "up"), now: Math.max(0, (t.speed ?? 0) - now) };
}

/** Сервер, который уже качает эту раздачу для нас, и её состояние на нём. */
function helping(hash) {
  for (const l of view.loaders) {
    const job = l.online && l.report?.jobs.find((j) => j.hash === hash);
    if (job && (l.from !== null || job.by.some(isMe))) return { l, job };
  }
  return null;
}
const ready = (l) => l.online && l.report;
const helper = () => view.loaders.find((l) => ready(l) && l.from === null) ?? view.loaders.find(ready);

function jobText(j) {
  const percent = j.size ? Math.floor((j.done / j.size) * 100) : 0;
  return j.error ? capital(j.error)
    : j.state === "ready" ? tr("Скачано, {size}", { size: size(j.size) })
    : j.state === "meta" ? tr("Ищу описание раздачи")
    : j.state === "checking" ? tr("Проверяю файлы")
    : tr("{n}% из {size}", { n: percent, size: size(j.size) }) + (j.down > 1000 ? `, ${perSecond(j.down)}` : "");
}

/** Первое нажатие спрашивает, второе выполняет. */
function twice(button, question, action) {
  if (button.dataset.sure) return action();
  button.dataset.sure = "1";
  button.textContent = question;
  setTimeout(() => delete button.dataset.sure, 4000);
}
const unload = (button, l, hash) =>
  twice(button, tr("Точно убрать?"), () => run(button, null, () => invoke("unload", { loader: l.id, hash })).then(refresh));

const opened = new Set(); // раскрытые раздачи

function drawTorrent(row, t) {
  const p = parts(t);
  const name = row.querySelector(".name");
  name.textContent = t.name || shortHash(t.hash);
  name.title = t.name;
  name.ariaExpanded = opened.has(t.hash);
  name.onclick = () => {
    opened.has(t.hash) ? opened.delete(t.hash) : opened.add(t.hash);
    drawTorrent(row, t);
  };

  const help = helping(t.hash);
  const button = row.querySelector(".help");
  const free = helper();
  button.hidden = !help && !(free && unfinished(t));
  button.classList.toggle("on", Boolean(help) && !help.job.error);
  if (!button.dataset.sure) {
    button.textContent = !help ? tr("Качать через сервер") : help.job.error ? tr("Убрать с сервера") : tr("Сервер помогает");
  }
  button.onclick = () => help ? unload(button, help.l, t.hash)
    : run(button, null, () => invoke("load_through", { loader: free.id, hash: t.hash })).then(refresh);

  const all = p.server + p.friend + p.other;
  const bar = row.querySelector(".bar");
  bar.hidden = t.progress === null || !unfinished(t);
  for (const kind of ["server", "friend", "other"]) {
    const part = all ? p[kind] / all : kind === "other" ? 1 : 0;
    bar.querySelector(`.${kind}`).style.width = `${(t.progress ?? 0) * part * 100}%`;
  }
  const through = { down: p.server + p.friend, up: t.by.reduce((n, s) => n + s.up, 0) };
  const state = !t.chosen ? [tr("Не ускоряется")] : [];
  if (unfinished(t) && t.progress !== null) {
    state.unshift(tr("{n}% из {size}", { n: Math.floor(t.progress * 100), size: size(t.size) }));
    if (t.speed > 1000) state.push(perSecond(t.speed));
    if (t.eta) state.push(tr("осталось {time}", { time: duration(t.eta) }));
  } else if (passed(through)) state.push(passed(through));
  row.querySelector(".state").textContent = state.join(" · ");

  const details = row.querySelector(".details");
  details.hidden = !opened.has(t.hash);
  if (details.hidden) return;
  const people = t.by.map((s) => [s.name, s.down, s.up, s.now.vd]);
  if (t.down !== null) people.push([tr("Остальные"), p.other, p.up, p.now]);
  details.querySelector("table").hidden = !people.length;
  details.querySelector("tbody").replaceChildren(...people.map(([who, down, up, now]) => {
    const line = document.createElement("tr");
    for (const text of [who, size(down), size(up), now > 1000 ? perSecond(now) : ""]) line.insertCell().textContent = text;
    return line;
  }));
  const job = details.querySelector(".job");
  job.hidden = !help;
  if (help) job.textContent = tr("На сервере {host}: {state}", { host: help.l.host, state: jobText(help.job) });
  const box = details.querySelector("input");
  if (!box.disabled) box.checked = t.chosen;
  box.onchange = () => run(box, null, async () => {
    await invoke("choose_torrent", { hash: t.hash, on: box.checked });
    await askTorrents(true);
  }).then(refresh);
}

let showDone = false;
$("done-open").onclick = () => (showDone = !showDone, drawTorrents());

function drawTorrents() {
  const { running, client } = view;
  const all = running && torrents ? torrents.list : [];
  const going = all.filter(unfinished);
  const done = all.filter((t) => !unfinished(t));
  fill($("torrents"), "torrent", going, (t) => t.hash, drawTorrent);
  fill($("done"), "torrent", done, (t) => t.hash, drawTorrent);
  $("legend").hidden = !going.some((t) => t.progress);
  $("torrents-none").hidden = going.length > 0;
  $("torrents-none").textContent = !running ? tr("Список появится, когда вы включите программу.")
    : client.error ? capital(client.error)
    : !torrents ? tr("Проверяю торрент-клиент…") : tr("Сейчас ничего не качается.");
  $("done-open").hidden = !done.length;
  $("done").hidden = !showDone || !done.length;
  $("done-open").ariaExpanded = showDone;
  $("done-link").textContent = showDone ? tr("Скрыть") : tr("Показать");
  const up = done.flatMap((t) => t.by).reduce((n, s) => n + s.up, 0);
  $("done-text").textContent = count(done.length, "Скачана {n} раздача|Скачано {n} раздачи|Скачано {n} раздач")
    + (up >= NOTHING ? `, ${tr("через программу отдано {size}", { size: size(up) })}` : "");
  const others = running && torrents ? torrents.others : 0;
  $("others").hidden = !others;
  $("others").textContent = count(others,
    "Ещё {n} раздача не участвует: остановлена или с закрытого трекера|Ещё {n} раздачи не участвуют: остановлены или с закрытых трекеров|Ещё {n} раздач не участвуют: остановлены или с закрытых трекеров");
}

// ---- друзья и серверы ----

function friendText(f) {
  if (f.pending && !f.online) return ["wait", tr("Ждёт, пока друг будет в сети")];
  if (!f.online && f.denied) return ["bad", tr("Удалил вас из друзей. Попросите новое приглашение")];
  if (!f.online) return ["", tr("Не в сети")];
  if (f.nobody_adds) return ["wait", tr("Есть общие раздачи, но обмен не начнётся: хотя бы одному из вас нужен qBittorrent")];
  const path = { direct: tr("В сети, напрямую"), relay: tr("В сети, через сервер") }[f.path] ?? tr("Соединяюсь");
  return ["ok", `${path}. ${f.common ? tr("Общих раздач: {n}", { n: f.common }) : tr("Общих раздач нет")}`];
}

const ownLoaders = () => view.loaders.filter((l) => l.from === null);
const loaderOf = (host) => view.loaders.find((l) => l.host === host);

function loaderText(l) {
  const from = l.from === null ? "" : `${tr("Владелец: {name}.", { name: l.from })} `;
  if (!view.running) return ["", from + tr("Проверю, когда включите")];
  if (!l.online) return l.denied ? ["bad", tr("Сервер вас больше не пускает")] : ["", from + tr("Не в сети")];
  const jobs = l.report?.jobs ?? [];
  const going = jobs.filter((j) => j.state !== "ready" && !j.error).length;
  const free = l.report ? `. ${tr("Свободно {size}", { size: size(l.report.free) })}` : "";
  return ["ok", from + (going ? count(going, "Качает {n} раздачу|Качает {n} раздачи|Качает {n} раздач")
    : jobs.length ? count(jobs.length, "Скачана {n} раздача|Скачано {n} раздачи|Скачано {n} раздач") : tr("Готов качать")) + free];
}

/** Чей это сервер, если он пришёл от друга. Друга могли уже удалить. */
function ownerText(host) {
  const name = view.server_from[host];
  return name === undefined ? "" : name ? tr("Сервер друга: {name}", { name }) : tr("Сервер друга, которого уже нет в списке");
}

/** Связь с друзьями и загрузка торрентов: для пользователя это один сервер. */
function serverText(host) {
  const l = loaderOf(host);
  const relay = view.servers.includes(host);
  const states = {
    own: ["ok", tr("Связь с друзьями работает")],
    fallback: ["bad", tr("Связь через него не работает, пока заменяют общие серверы")],
    denied: ["bad", tr("Не пускает, попросите новый код")],
  };
  const from = l ? "" : ownerText(host);
  const [state, link] = !relay ? ["", ""] : !view.running ? ["", tr("Проверю, когда включите")]
    : states[view.server_state] ?? ["wait", tr("Подключаюсь")];
  if (!l) return [state, lines(from, link)];
  const [loader, text] = loaderText(l);
  const worst = ["bad", "wait", ""].find((s) => s === loader || (relay && s === state)) ?? "ok";
  return [worst, view.running ? lines(link, text) : text];
}

/** Рисует строку и возвращает скорость друга или сервера. */
function drawPeer(row, peer, name, [state, text], open) {
  row.querySelector(".name").onclick = open;
  row.querySelector(".dot").className = `dot ${state}`;
  row.querySelector("b").textContent = name;
  row.querySelector("small").textContent = lines(text, peer && passed(peer.total));
  const v = peer?.online ? speed(peer, performance.now()) : { vd: 0, vu: 0 };
  row.querySelector(".speed").textContent = [v.vd > 1000 && `↓ ${perSecond(v.vd)}`, v.vu > 1000 && `↑ ${perSecond(v.vu)}`].filter(Boolean).join(" ");
  return v;
}

/** Рисует друзей и серверы, возвращает скорость всех вместе. */
function drawPeople({ friends, loaders, servers }) {
  const all = { down: 0, up: 0 };
  const add = ({ vd, vu }) => (all.down += vd, all.up += vu);
  const own = ownLoaders();
  fill($("list"), "row", friends, (f) => f.id, (row, f) => {
    add(drawPeer(row, f, f.name, friendText(f), () => openFriend(f.id)));
    const access = row.querySelector(".access");
    const on = own.some((l) => l.allowed.includes(f.id));
    access.hidden = !own.length;
    access.classList.toggle("on", on);
    access.ariaPressed = on;
    access.textContent = on ? tr("Сервер разрешён") : tr("Разрешить сервер");
    access.title = tr("Может ли друг качать через ваш сервер");
    access.onclick = () => run(access, null, async () => {
      for (const l of own) await invoke("set_access", { loader: l.id, friend: f.id, on: !on });
    }).then(refresh);
  });
  const hosts = [...new Set([...servers, ...loaders.map((l) => l.host)])];
  fill($("servers"), "row", hosts, (host) => host, (row, host) =>
    add(drawPeer(row, loaderOf(host), host, serverText(host), () => openServer(host))));
  $("empty").hidden = friends.length > 0;
  $("servers-none").hidden = hosts.length > 0;
  return all;
}

// ---- главный экран ----

/** Медленнее идут только служебные сообщения клиентов, это ещё не обмен. */
const EXCHANGE = 20_000;

/** Что программа даёт прямо сейчас. `total`: вся загрузка клиента, если он её сообщает. */
function exchangeText({ down, up }, total) {
  if (down > EXCHANGE) {
    const part = perSecond(down);
    return total ? tr("Через программу {part} из {all}", { part, all: perSecond(Math.max(total, down)) })
      : tr("Через программу {part}", { part });
  }
  return up > EXCHANGE ? tr("Отдаю через программу {speed}", { speed: perSecond(up) }) : tr("Сейчас обмена нет");
}

/** Пока клиент открывается, повторно запускать его не предлагаем. */
const LAUNCH_LIMIT = 20_000;
let launchedAt = -Infinity;
function drawClient(c, running) {
  if (!c.error) launchedAt = -Infinity;
  const starting = performance.now() - launchedAt < LAUNCH_LIMIT;
  $("client-launch").hidden = !c.can_launch || starting;
  $("client-name").textContent = tr(CLIENTS[c.kind]);
  const [state, text] = starting ? ["wait", tr("запускается…")]
    : c.can_launch ? ["bad", tr("не запущен")]
    : !running ? ["", ""]
    : c.error ? ["bad", tr("не подключён")] : ["ok", tr("подключён")];
  $("client").querySelector(".dot").className = `dot ${state}`;
  $("client-text").textContent = text;
}

/** Польза за всё время: видно, что и от кого получено благодаря программе. */
function drawTotal({ since, friends, servers }) {
  const all = { down: friends.down + servers.down, up: friends.up + servers.up };
  $("total").hidden = all.down + all.up < NOTHING;
  if ($("total").hidden) return;
  const date = new Date(since * 1000).toLocaleDateString(language.code, { day: "numeric", month: "long", year: "numeric" });
  const both = passed(friends) && passed(servers);
  $("total").textContent = lines(
    tr("За всё время через программу получено {down}, отдано {up}", { down: size(all.down), up: size(all.up) }),
    both && tr("Друзья: получено {down}, отдано {up}", { down: size(friends.down), up: size(friends.up) }),
    both && tr("Сервер: получено {down}, отдано {up}", { down: size(servers.down), up: size(servers.up) }));
  $("total").title = tr("Считаю с {date}", { date });
}

function drawHome() {
  const { running, friends, loaders, error } = view;
  drawUpdate();
  const sum = drawPeople(view);
  if (!busy) {
    document.body.classList.toggle("on", running);
    $("switch").setAttribute("aria-checked", running);
    $("hero-title").textContent = !running ? tr("Выключено") : sum.down > EXCHANGE ? tr("Ускоряю загрузку") : tr("Включено");
    $("hero-text").textContent = error ? capital(error)
      : !running ? tr("Друзья сейчас не могут подключиться к вам")
      : friends.length + loaders.length ? exchangeText(sum, view.client.down) : tr("Осталось добавить друга");
  }
  drawTotal(view.total);
  drawTorrents();
  drawClient(view.client, running);
  $("trouble").hidden = !running || view.server_state !== "unstable" || friends.some((f) => f.online);
}

async function refresh() {
  try {
    view = await invoke("status");
  } catch (e) {
    toast(String(e));
    return;
  }
  if (view.notices.length) toast(view.notices.join("\n"));
  if (!screen) view.client ? show("home") : await openSetup();
  if (screen !== "home") return;
  if (view.running && view.visible) await askTorrents();
  drawHome();
  if ($("server").open) drawServer();
}

function drawUpdate() {
  const { available, progress } = view.update;
  const going = progress !== null;
  $("update").hidden = !available && !going;
  $("update-go").hidden = going;
  $("update-text").textContent = !going ? tr("Вышла версия {version}", { version: available })
    : progress < 100 ? tr("Скачиваю обновление: {n}%", { n: progress }) : tr("Устанавливаю, программа сейчас перезапустится");
}
$("update-go").onclick = (e) => run(e.currentTarget, null, () => invoke("install_update"));

$("switch").onclick = async () => {
  const on = !view.running;
  busy = true;
  $("switch").setAttribute("aria-checked", on);
  $("hero-text").textContent = on ? tr("Включаю…") : tr("Выключаю…");
  await run($("switch"), null, () => invoke("set_enabled", { on }));
  busy = false;
  await refresh();
};

// ---- настройка торрент-клиента ----

let firstSetup = false; // спрашиваем в начале: к концу настройки клиент уже записан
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
    el.querySelector("small").textContent = tr(has(kind) ? yes : no);
  }
  const current = view.client;
  firstSetup = !current;
  const kind = current?.kind ?? found[0]?.kind ?? "manual";
  const radio = $(`choice-${kind}`).querySelector("input");
  radio.checked = !radio.disabled;
  if (current?.kind === "manual") {
    $("manual-port").value = current.port;
    $("manual-links").value = current.hashes.join("\n");
  }
  $("setup-name").value = view.name || (await invoke("suggested_name"));
  $("setup-cancel").hidden = !current;
  // Потом это меняют в настройках.
  $("setup-lang").hidden = $("setup-auto-field").hidden = Boolean(current);
  $("setup-error").textContent = "";
  drawManual();
  show("setup");
}

const chosen = () => $("setup-form").elements.client.value;
function drawManual() {
  $("manual").hidden = chosen() !== "manual";
}
$("setup-form").onchange = drawManual;
$("setup-lang").onchange = (e) => run(e.currentTarget, "setup-error", () => changeLanguage($("setup-lang").value));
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
  if (firstSetup) {
    await invoke("autostart", { on: $("setup-auto").checked }).catch(toast);
    await invoke("set_enabled", { on: true });
  }
  show("home");
  await refresh();
}

$("setup-form").onsubmit = (e) => run(submitter(e), "setup-error", async () => {
  if (!chosen()) throw tr("выберите программу");
  await invoke("set_name", { name: $("setup-name").value });
  if (chosen() === "qbittorrent") return connectQb();
  if (chosen() === "utorrent") await invoke("use_utorrent");
  else {
    const links = $("manual-links").value.split("\n").map((l) => l.trim()).filter(Boolean);
    const port = Number($("manual-port").value);
    if (!Number.isInteger(port) || port < 1 || port > 65535) throw tr("укажите порт от 1 до 65535");
    if (!links.length) throw tr("добавьте хотя бы одну magnet-ссылку");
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
  $("qb-text").textContent = tr("Проверяю qBittorrent…");
  try {
    while (me === qbRun) {
      const step = await invoke("connect_qbittorrent", { password, reset });
      if (me !== qbRun) return;
      if (step === "ready") return await finishSetup();
      if (step === "password") {
        $("qb-wait").hidden = true;
        $("qb-password").hidden = false;
        if (password) $("qb-error").textContent = tr("Пароль не подошёл");
        $("qb-pass").focus();
        return;
      }
      if (step === "starting") {
        reset = false; // настройки уже записаны, повторять не нужно
        since ||= performance.now();
        if (performance.now() - since > START_LIMIT) throw tr("qBittorrent не отвечает. Откройте его и попробуйте ещё раз");
      }
      $("qb-text").textContent = tr(QB_TEXT[step]);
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

const newInvite = async () => ($("invite-code").value = await invoke("invite", { loader: $("invite-loader").checked }));
$("invite-loader").onchange = (e) => run(e.currentTarget, "invite-error", newInvite);
$("open-invite").onclick = (e) => run(e.currentTarget, null, async () => {
  $("invite-loader").checked = false;
  $("invite-loader-field").hidden = !ownLoaders().length;
  await newInvite();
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
    throw tr("не получилось скопировать, попробуйте ещё раз");
  }
  toast(done);
}
$("invite-copy").onclick = (e) => run(e.currentTarget, "invite-error", async () => {
  $("invite-code").select();
  await copy($("invite-code").value, tr("Код скопирован, отправьте его другу"));
  $("invite").close();
});

$("open-join").onclick = () => {
  $("join-code").value = "";
  $("join-error").textContent = "";
  $("join").showModal();
};
$("join-form").onsubmit = (e) => run(submitter(e), "join-error", async () => {
  const server = await invoke("enter_code", { code: $("join-code").value });
  $("join").close();
  if (server) toast(tr("Сервер {host} добавлен", { host: server }));
  await refresh();
});

let friend = null;
function openFriend(id) {
  friend = view.friends.find((f) => f.id === id);
  $("friend-name").value = friend.name;
  $("friend-remove").textContent = tr("Удалить");
  $("friend").showModal();
}
$("friend-form").onsubmit = (e) => run(submitter(e), null, async () => {
  await invoke("rename_friend", { id: friend.id, name: $("friend-name").value });
  $("friend").close();
  await refresh();
});
$("friend-remove").onclick = (e) => {
  const button = e.currentTarget;
  if (button.textContent === tr("Удалить")) {
    button.textContent = tr("Точно удалить?");
    return;
  }
  run(button, null, async () => {
    await invoke("remove_friend", { id: friend.id });
    $("friend").close();
    await refresh();
  });
};

// ---- серверы ----

const { Channel } = window.__TAURI__.core;

$("trouble-go").onclick = (e) => openInstall(e.currentTarget);

let server = "";
let serverLink = ""; // проверка связи с открытым сервером
function openServer(host) {
  server = host;
  $("server-name").textContent = host;
  $("server-error").textContent = "";
  $("server-remove").textContent = tr("Удалить");
  serverLink = "";
  if (view.servers.includes(host)) {
    serverLink = tr("Проверяю связь…");
    const done = (text) => () => {
      if (server === host) serverLink = text;
      drawServer();
    };
    invoke("check_server", { host }).then(done(tr("Связь с друзьями работает")), (e) => done(capital(String(e)))());
  }
  drawServer();
  $("server").showModal();
}

function drawServer() {
  const l = loaderOf(server);
  const relay = view.servers.includes(server);
  const removing = $("server-remove").textContent !== tr("Удалить");
  const foreign = server in view.server_from; // чужим сервером распоряжается его владелец
  $("server-text").textContent = lines(ownerText(server), serverLink,
    l ? loaderText(l)[1] : !foreign && tr("Сам раздачи не качает"),
    l && !l.applied && l.from === null && tr("Изменения вступят в силу, когда сервер будет на связи."));
  // Свои раздачи видны на главном экране, здесь только остальные.
  const listed = new Set((torrents?.list ?? []).map((t) => t.hash));
  const jobs = (l?.report?.jobs ?? []).filter((j) => !(listed.has(j.hash) && helping(j.hash)));
  $("server-jobs").hidden = !jobs.length;
  fill($("jobs"), "action-row", jobs, (j) => j.hash, (row, j) => {
    row.querySelector("b").textContent = j.name || shortHash(j.hash);
    const names = j.by.map((id) => view.friends.find((f) => f.id === id)?.name ?? tr("вы"));
    row.querySelector("small").textContent = lines(jobText(j), l.from === null && names.length && tr("Для кого: {names}", { names: names.join(", ") }));
    const button = row.querySelector("button");
    if (!button.dataset.sure) button.textContent = tr("Убрать");
    button.onclick = () => unload(button, l, j.hash);
  });
  $("server-loader").hidden = removing || !relay || foreign || Boolean(l);
  $("server-copy").hidden = removing || !relay || foreign;
  $("server-note").hidden = !relay || foreign;
  $("server-note").textContent = whoKnows();
  $("server-remove").hidden = !relay;
}

/** Знают ли друзья о наших серверах. Код нужен, только если сами они узнать не могут. */
function whoKnows() {
  const late = view.friends.filter((f) => !f.pending && !f.knows_servers).map((f) => f.name);
  return late.length
    ? tr("Ещё не знают о сервере: {names}. Узнают сами, когда будут на связи и с новой версией программы. Если ждать не хочется, отправьте код сервера.", { names: late.join(", ") })
    : tr("Друзьям отправлять ничего не нужно: их программы узнают о сервере сами.");
}

const copyServer = async (host) => copy(await invoke("server_code", { host }), tr("Код сервера скопирован"));
$("server-copy").onclick = (e) => run(e.currentTarget, "server-error", async () => {
  await copyServer(server);
  $("server").close();
});
$("server-remove").onclick = (e) => {
  const button = e.currentTarget;
  if (button.textContent === tr("Удалить")) {
    button.textContent = tr("Точно удалить?");
    $("server-error").textContent = tr("Друзья, с которыми вы связаны через него, могут отключиться. На самом VPS ничего не изменится");
    drawServer();
    return;
  }
  run(button, "server-error", async () => {
    await invoke("remove_server", { host: server });
    $("server").close();
    await refresh();
  });
};

$("server-loader").onclick = (e) => {
  $("server").close();
  openInstall(e.currentTarget, server);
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
  $("ssh-password-label").textContent = byKey() ? tr("Пароль ключа, если он есть") : tr("Пароль");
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
const goHome = () => (show("home"), drawHome());
$("install-back").onclick = () => (forgetPassword(), goHome());
for (const b of document.querySelectorAll("[data-install-cancel]")) {
  b.onclick = () => ($("install-error").textContent = "", installPart("install-form"));
}
$("install-finish").onclick = goHome;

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

const lookAtServer = (button) => work(button, "install-form", tr("Смотрю, что уже есть на сервере…"), false, async () => {
  found = await invoke("look_at_server", sshAccess());
  if (!found) return openSetupPart(false);
  // Работающий сервер, к которому просили добавить загрузку: спрашивать не о чем.
  if (wanted === found.host && canAdd()) return addLoader();
  openFound();
});

const canAdd = () => found.running && found.loader === "none" && Boolean(found.email);
/** Связь на сервере уже настроена, она не прервётся: добавляется только загрузка торрентов. */
async function addLoader() {
  $("install-long").hidden = false;
  const what = { host: found.host, email: found.email, loader: true, again: false };
  await installed(await invoke("install_server", { ...sshAccess(), what, progress: progress() }));
}

const LOADER_TEXT = {
  none: "",
  stopped: "Загрузка торрентов установлена, но не работает. Её исправит переустановка.",
  mine: "Загрузка торрентов тоже подключится.",
  other: "",
};
function openFound() {
  const { host, running, loader } = found;
  $("found-host").textContent = host;
  $("found-text").textContent = running
    ? `${tr("Можно просто подключить его, переустанавливать не нужно.")} ${tr(LOADER_TEXT[loader])}`.trim()
    : tr("Но сейчас он не работает. Переустановите его: коды, которые вы отправили друзьям, останутся рабочими.");
  $("found-add-field").hidden = !canAdd();
  $("found-add").checked = canAdd();
  $("found-take").checked = false;
  $("found-loader").hidden = !running || loader !== "other";
  $("found-connect").hidden = !running;
  $("found-again").className = running ? "secondary" : "primary";
  installPart("install-found");
}
$("found-again").onclick = () => openSetupPart(true);

$("found-connect").onclick = (e) => work(e.currentTarget, "install-found", tr("Подключаюсь к серверу…"), false, async () => {
  if ($("found-add").checked) return addLoader();
  const args = { ...sshAccess(), takeLoader: $("found-take").checked, progress: progress() };
  await installed(await invoke("connect_server", args));
});

let again = false;
function openSetupPart(reinstall) {
  again = reinstall;
  $("ssh-host").value = found?.host ?? wanted ?? $("ssh-host").value;
  $("ssh-email").value = found?.email || $("ssh-email").value;
  $("ssh-loader").checked = Boolean(wanted) || found?.loader !== "none";
  $("install-go").textContent = again ? tr("Переустановить") : tr("Установить");
  drawPlan();
  installPart("install-setup");
}
function drawPlan() {
  const loader = $("ssh-loader").checked;
  const plan = again
    ? tr("Программа пересоздаст контейнеры на сервере, связь через него прервётся на минуту. Если домен прежний, коды у друзей продолжат работать. Скачанное останется.")
    : loader
      ? tr("Программа поставит Docker, если его нет, откроет порты 443, 7842 и 26910 и запустит два контейнера: для связи и для загрузки торрентов. Остальное на сервере не изменится.")
      : tr("Программа поставит Docker, если его нет, откроет порты 443 и 7842 и запустит один контейнер. Остальное на сервере не изменится.");
  const taken = loader && found?.loader === "other"
    ? ` ${tr("Загрузкой торрентов сейчас управляет другая копия TorrentSpeedy, она и её друзья потеряют к ней доступ.")}` : "";
  $("install-plan").textContent = plan + taken;
}
$("ssh-loader").onchange = drawPlan;

function progress() {
  const channel = new Channel();
  channel.onmessage = (line) => { if (line) $("install-step").textContent = line; };
  return channel;
}

$("install-setup").onsubmit = (e) => work(submitter(e), "install-setup", tr("Подключаюсь к серверу…"), true, async () => {
  const what = { host: $("ssh-host").value, email: $("ssh-email").value, loader: $("ssh-loader").checked, again };
  await installed(await invoke("install_server", { ...sshAccess(), what, progress: progress() }));
});

async function installed({ host, problem }) {
  server = host;
  forgetPassword();
  $("install-host").textContent = server;
  await refresh();
  $("install-friends").textContent = whoKnows();
  $("install-access").hidden = !ownLoaders().some((l) => l.host === server);
  $("install-problem").textContent = problem
    ? tr("Загрузка торрентов не включилась: {problem}. Связь с друзьями работает, а загрузку можно включить потом: нажмите на сервер на главном экране.", { problem }) : "";
  installPart("install-done");
}

// ---- настройки ----

$("open-settings").onclick = (e) => run(e.currentTarget, null, async () => {
  $("settings-name").value = view.name;
  $("settings-lang").value = language.code;
  $("settings-error").textContent = "";
  $("settings-auto").checked = await invoke("autostart", { on: null });
  $("settings-update").checked = await invoke("auto_update", { on: null });
  $("settings-new").checked = !view.only_chosen;
  $("settings-version").textContent = tr("Версия {version}", { version: view.update.current });
  $("settings").showModal();
});
$("settings-form").onsubmit = (e) => run(submitter(e), "settings-error", async () => {
  await invoke("set_name", { name: $("settings-name").value });
  const on = $("settings-auto").checked;
  if (on !== (await invoke("autostart", { on: null }))) await invoke("autostart", { on });
  await invoke("auto_update", { on: $("settings-update").checked });
  await invoke("only_chosen", { on: !$("settings-new").checked });
  const lang = $("settings-lang").value;
  if (lang !== language.code) return changeLanguage(lang);
  $("settings").close();
  await refresh();
});
$("settings-check").onclick = (e) => run(e.currentTarget, "settings-error", async () => {
  const found = await invoke("check_update");
  if (!found) {
    $("settings-version").textContent = tr("Версия {version}, последняя", { version: view.update.current });
    return;
  }
  $("settings").close();
  show("home");
  await refresh();
});
$("settings-report").onclick = (e) => run(e.currentTarget, "settings-error", async () => {
  await copy(await invoke("report"), tr("Отчёт скопирован, его можно вставить в сообщение"));
  $("settings").close();
});

async function loop() {
  await refresh();
  setTimeout(loop, 1000);
}
invoke("language", { new: null }).then((l) => (language = l)).catch(toast).then(translatePage).then(loop);
