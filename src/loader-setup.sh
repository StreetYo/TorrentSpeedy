#!/bin/bash
# Ставит на сервер загрузчик TorrentSpeedy: он качает раздачи для владельца и тех, кому тот разрешил.
# Всё лежит в /opt/torrentspeedy-loader и контейнере torrentspeedy-loader. Docker уже стоит вместе с relay.
set -euo pipefail

PROGRAM='{{PROGRAM}}'
PORT=26910
NAME=torrentspeedy-loader
DIR=/opt/torrentspeedy-loader
NEED_KB=4000000

SETUP=$(cat <<'SETUP'
{{SETUP}}
SETUP
)

trap 'rm -f "$PROGRAM"' EXIT
fail() { echo "ОШИБКА: $*" >&2; exit 1; }

[ "$(uname -m)" = x86_64 ] || fail "загрузка торрентов работает только на серверах x86_64, а здесь $(uname -m)"
[ "$(df -Pk /opt | awk 'NR == 2 {print $4}')" -gt "$NEED_KB" ] || fail "на сервере меньше 4 ГБ свободного места"
if ! docker container inspect "$NAME" >/dev/null 2>&1 && ss -Hltnu "sport = :$PORT" | grep -q .; then
    fail "порт $PORT занят другой программой"
fi

echo "Готовлю загрузчик, это может занять пару минут..."
mkdir -p "$DIR/image" "$DIR/data"
chmod 700 "$DIR"
gzip -dc "$PROGRAM" > "$DIR/image/torrentspeedy"
# COPY --chmod не понимает Docker из пакетов Ubuntu, поэтому права ставим здесь.
chmod 755 "$DIR/image/torrentspeedy"
cat > "$DIR/image/Dockerfile" <<'DOCKERFILE'
FROM python:3.13-slim
RUN pip install --no-cache-dir --disable-pip-version-check --root-user-action=ignore libtorrent==2.1.3
COPY torrentspeedy /usr/local/bin/torrentspeedy
USER 10001:10001
ENTRYPOINT ["torrentspeedy", "--data-dir", "/data", "serve"]
DOCKERFILE
docker build -t "$NAME" "$DIR/image" >"$DIR/build.log" 2>&1 || {
    tail -5 "$DIR/build.log" >&2
    fail "не собрать загрузчик. Возможно, серверу недоступны Docker Hub или PyPI. Подробности на сервере в $DIR/build.log"
}
chown -R 10001:10001 "$DIR/data"

# Прошлый загрузчик останавливаем только сейчас, когда новый готов. Скачанное и права остаются.
docker rm -f "$NAME" >/dev/null 2>&1 || true
limits=(--cap-drop ALL --security-opt no-new-privileges --read-only --tmpfs /tmp -v "$DIR/data:/data")
id=$(docker run --rm -i "${limits[@]}" "$NAME" --init <<<"$SETUP") || fail "загрузчик не запускается"

echo "Запускаю загрузчик..."
# Если серверу не хватит памяти, пострадает загрузчик, а не relay.
docker run -d --init --name "$NAME" --restart unless-stopped "${limits[@]}" \
    --oom-score-adj 500 --log-opt max-size=5m --log-opt max-file=2 \
    -p "$PORT:$PORT/tcp" -p "$PORT:$PORT/udp" "$NAME" </dev/null >/dev/null
for _ in $(seq 30); do
    if docker logs "$NAME" 2>&1 | grep -q '^Клиент: отвечает'; then
        docker image prune -f >/dev/null 2>&1 || true
        echo "loader=$id"
        exit 0
    fi
    sleep 1
done
docker logs --tail 5 "$NAME" >&2
fail "загрузчик не запустился"
