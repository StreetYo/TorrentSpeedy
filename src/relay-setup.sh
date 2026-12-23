#!/bin/bash
# Ставит свой relay для TorrentSpeedy. Внутри секретный токен: не публикуйте этот файл.
# Если нужно, ставит Docker и открывает порты в ufw. Остальное лежит в /opt/torrentspeedy-relay
# и контейнере torrentspeedy-relay.
set -euo pipefail

HOST='{{HOST}}'
IMAGE='{{IMAGE}}'
# «yes»: пересоздать контейнер, даже если настройки те же. Сертификат и токен сохраняются.
AGAIN='{{AGAIN}}'
NAME=torrentspeedy-relay
DIR=/opt/torrentspeedy-relay

CONFIG=$(cat <<'CONFIG'
# Порт 80 не нужен: сертификат выдаётся через 443.
http_bind_addr = "127.0.0.1:3340"
enable_quic_addr_discovery = true
enable_metrics = false
relay_urls = ["https://{{HOST}}/"]
access.shared_token = ["{{TOKEN}}"]

[tls]
https_bind_addr = "0.0.0.0:443"
quic_bind_addr = "0.0.0.0:7842"
hostname = ["{{HOST}}"]
cert_mode = "LetsEncrypt"
cert_dir = "/data/certs"
contact = "{{EMAIL}}"
CONFIG
)

fail() { echo "ОШИБКА: $*" >&2; exit 1; }

# Ждёт, пока relay ответит по HTTPS с настоящим сертификатом.
wait_ready() {
    echo "Жду сертификат для $HOST..."
    for _ in $(seq 60); do
        if curl -fsS -m 5 -o /dev/null --resolve "$HOST:443:127.0.0.1" "https://$HOST/ping" 2>/dev/null; then
            echo "ГОТОВО: https://$HOST работает."
            exit 0
        fi
        [ "$(docker inspect -f '{{.State.Running}}' "$NAME")" = true ] || break
        sleep 2
    done
    docker logs --tail 20 "$NAME" >&2
    fail "сертификат не получен. Проверьте, что $HOST указывает на этот сервер, а порты 443/tcp и 7842/udp открыты в панели хостера"
}

[ "$(id -u)" = 0 ] || fail "запустите от root: sudo bash $0"

if command -v docker >/dev/null; then
    docker info >/dev/null 2>&1 || fail "Docker установлен, но не запущен"
    running=$(docker inspect -f '{{.State.Running}} {{.Config.Image}}' "$NAME" 2>/dev/null || true)
    if [ "$AGAIN" != yes ] && [ "$running" = "true $IMAGE" ] && [ "$(cat "$DIR/relay.toml" 2>/dev/null)" = "$CONFIG" ]; then
        echo "Relay уже установлен с такими же настройками, ничего не меняю."
        wait_ready
    fi
    # Прошлая копия relay не должна считаться чужой программой на порту.
    docker rm -f "$NAME" >/dev/null 2>&1 || true
fi
if ss -Hltn 'sport = :443' | grep -q .; then
    ss -Hltnp 'sport = :443' >&2
    fail "порт 443 занят другой программой, ничего не изменено"
fi
if ss -Hlun 'sport = :7842' | grep -q .; then
    fail "порт 7842/udp занят другой программой, ничего не изменено"
fi

if ! command -v docker >/dev/null || ! command -v curl >/dev/null; then
    command -v apt-get >/dev/null ||
        fail "нет Docker или curl. Сам скрипт ставит их только в Ubuntu и Debian: https://docs.docker.com/engine/install/"
    echo "Ставлю Docker, это может занять пару минут..."
    export DEBIAN_FRONTEND=noninteractive
    packages=(ca-certificates curl)
    command -v docker >/dev/null || packages+=(docker.io)
    apt=(apt-get -qq -y -o DPkg::Lock::Timeout=300)
    "${apt[@]}" update >/dev/null || fail "не обновить список пакетов"
    "${apt[@]}" install --no-install-recommends "${packages[@]}" </dev/null >/dev/null || fail "не установить Docker"
    docker info >/dev/null 2>&1 || fail "Docker установлен, но не запустился"
fi

if command -v ufw >/dev/null && ufw status | grep -q '^Status: active'; then
    echo "Открываю порты 443/tcp и 7842/udp в ufw..."
    ufw allow 443/tcp >/dev/null
    ufw allow 7842/udp >/dev/null
fi

mkdir -p "$DIR/certs"
chmod 700 "$DIR"
umask 077
printf '%s\n' "$CONFIG" > "$DIR/relay.toml"

echo "Скачиваю и запускаю relay..."
# Сеть хоста нужна, чтобы relay видел настоящие адреса и помогал пробивать NAT.
docker run -d --name "$NAME" --restart unless-stopped --network host \
    --log-opt max-size=10m --log-opt max-file=3 \
    -v "$DIR:/data" "$IMAGE" --config-path /data/relay.toml </dev/null >/dev/null

wait_ready
