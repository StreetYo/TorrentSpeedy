"""Качает раздачи на сервере. Кусок может получить только друг, то есть адрес из туннеля.

Команды приходят по одной строке JSON, на каждую уходит ровно одна строка ответа.
"""
import base64
import ipaddress
import json
import os
import shutil
import sys

import libtorrent as lt

FOLDER, PORT = sys.argv[1], int(sys.argv[2])
FRIENDS = ipaddress.ip_network("127.77.0.0/16")
EVERYONE = (("0.0.0.0", "255.255.255.255"), ("::", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"))
ALONE = lt.torrent_flags.disable_dht | lt.torrent_flags.disable_pex | lt.torrent_flags.disable_lsd


def only_friends(for_all, for_friends):
    rules = lt.ip_filter()
    for first, last in EVERYONE:
        rules.add_rule(first, last, for_all)
    rules.add_rule(str(FRIENDS[0]), str(FRIENDS[-1]), for_friends)
    return rules


def start():
    session = lt.session({
        "listen_interfaces": f"0.0.0.0:{PORT},[::]:{PORT}",
        "enable_lsd": False, "enable_upnp": False, "enable_natpmp": False,
        "connections_limit": 400,
        # Туннель к другу мог быть ещё не готов, минуту ждать незачем.
        "min_reconnect_time": 10,
        # Чужим не открываем ни одного слота раздачи и не дарим куски без слота.
        "unchoke_slots_limit": 0,
        "allowed_fast_set_size": 0,
        "alert_mask": 0,
    })
    # Друзьям слоты не нужны. libtorrent считает своими ещё и домашние сети, это убираем.
    everyone, friends = lt.session.global_peer_class_id, lt.session.local_peer_class_id
    for group, free in ((everyone, False), (friends, True)):
        rules = session.get_peer_class(group)
        rules["ignore_unchoke_slots"] = free
        session.set_peer_class(group, rules)
    session.set_peer_class_filter(only_friends(1 << everyone, 1 << everyone | 1 << friends))
    # Действует только на раздачи с флагом apply_ip_filter: его получают скачанные.
    session.set_ip_filter(only_friends(1, 0))
    return session


session = start()
handles = {}


def place(key):
    return os.path.join(FOLDER, key)


def read(torrent):
    info = lt.torrent_info(lt.bdecode(base64.b64decode(torrent)))
    if info.priv():
        raise ValueError("раздача с закрытого трекера, через сервер её качать нельзя")
    return info


def names(hashes):
    """Под какими номерами клиенты знают раздачу. У гибридных (v1 и v2) qBittorrent берёт начало v2."""
    return {str(hashes.v1), str(hashes.get_best())}


def leave_swarm(handle):
    """Раздача скачана: уходим из общей сети, доступ остаётся только у друзей."""
    handle.replace_trackers([])
    handle.set_flags(ALONE | lt.torrent_flags.apply_ip_filter)


def probe(torrent, **_):
    return {"size": read(torrent).total_size()}


def add(hash, torrent=None, magnet=None, done=False, **_):
    if torrent:
        params = lt.add_torrent_params()
        params.ti = read(torrent)
        hashes = params.ti.info_hashes()
    else:
        params = lt.parse_magnet_uri(magnet)
        hashes = params.info_hashes
    if hash not in names(hashes):
        raise ValueError("раздача не та, что в запросе")
    if any(names(hashes) & names(h.info_hashes()) for h in handles.values()):
        raise ValueError("эту раздачу сервер уже качает под другим номером")
    params.save_path = place(hash)
    # Качаем всё сразу, без очереди. Адреса ограничим, когда раздача будет готова.
    off = lt.torrent_flags.auto_managed | lt.torrent_flags.paused | lt.torrent_flags.apply_ip_filter
    params.flags &= ~off
    if done:
        params.trackers = []
        params.flags |= ALONE | lt.torrent_flags.apply_ip_filter
    handles[hash] = session.add_torrent(params)
    if done:
        leave_swarm(handles[hash])


def remove(hash, **_):
    handle = handles.pop(hash, None)
    if handle:
        session.remove_torrent(handle, lt.session.delete_files)
    shutil.rmtree(place(hash), ignore_errors=True)


def peer(hash, ip, port, **_):
    handle = handles.get(hash)
    if handle and all(p.ip[0] != ip for p in handle.get_peer_info()):
        handle.connect_peer((ip, port))


STATES = {"checking_files": "checking", "checking_resume_data": "checking", "downloading_metadata": "meta"}


def status(**_):
    jobs = {}
    for key, handle in handles.items():
        s = handle.status()
        info = handle.torrent_file()
        state, error = STATES.get(str(s.state), "loading"), None
        if info and info.priv():
            error = "раздача с закрытого трекера"
        elif s.errc.value():
            error = s.errc.message()
        elif s.is_finished and info:
            state = "ready"
            leave_swarm(handle)
        jobs[key] = {
            "name": s.name, "size": info.total_size() if info else 0, "done": s.total_wanted_done if info else 0,
            "down": s.download_payload_rate, "state": state, "error": error,
        }
    return {"free": shutil.disk_usage(FOLDER).free, "jobs": jobs}


COMMANDS = {f.__name__: f for f in (probe, add, remove, peer, status)}
for line in sys.stdin:
    try:
        command = json.loads(line)
        answer = {"Ok": COMMANDS[command.pop("do")](**command)}
    except Exception as e:
        answer = {"Err": str(e)}
    print(json.dumps(answer), flush=True)
