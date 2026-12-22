#!/bin/bash
# Ставит свой relay для TorrentSpeedy. Внутри секретный токен: не публикуйте этот файл.
# Меняет только папку /opt/torrentspeedy-relay и контейнер torrentspeedy-relay.
set -euo pipefail

HOST='{{HOST}}'
IMAGE='{{IMAGE}}'
NAME=torrentspeedy-relay
DIR=/opt/torrentspeedy-relay

fail() { echo "ОШИБКА: $*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || fail "запустите от root: sudo bash $0"
command -v docker >/dev/null || fail "нет Docker, установка: https://docs.docker.com/engine/install/"
command -v curl >/dev/null || fail "нет curl, установите его: apt install curl"
docker info >/dev/null 2>&1 || fail "Docker установлен, но не запущен"

# Прошлая копия relay не должна считаться чужой программой на порту.
docker rm -f "$NAME" >/dev/null 2>&1 || true
if ss -Hltn 'sport = :443' | grep -q .; then
    ss -Hltnp 'sport = :443' >&2
    fail "порт 443 занят другой программой, ничего не изменено"
fi
if ss -Hlun 'sport = :7842' | grep -q .; then
    fail "порт 7842/udp занят другой программой, ничего не изменено"
fi

if command -v ufw >/dev/null && ufw status | grep -q '^Status: active'; then
    ufw status | grep -q '^443.*ALLOW' && ufw status | grep -q '^7842.*ALLOW' ||
        fail "включён ufw. Откройте порты и запустите снова: ufw allow 443/tcp && ufw allow 7842/udp"
fi

mkdir -p "$DIR/certs"
chmod 700 "$DIR"
umask 077
cat > "$DIR/relay.toml" <<'CONFIG'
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

# Сеть хоста нужна, чтобы relay видел настоящие адреса и помогал пробивать NAT.
docker run -d --name "$NAME" --restart unless-stopped --network host \
    --log-opt max-size=10m --log-opt max-file=3 \
    -v "$DIR:/data" "$IMAGE" --config-path /data/relay.toml </dev/null >/dev/null

echo "Relay запущен, жду сертификат для $HOST..."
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
