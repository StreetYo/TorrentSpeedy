# Ничего не меняет: показывает, что уже установлено, адреса домена и самого сервера.
running() { [ "$(docker inspect -f '{{.State.Running}}' "$1" 2>/dev/null)" = true ]; }
field() { sed -n "s/^$1 = \\[*\"\\([^\"]*\\)\"\\]*\$/$2=\\1/p" /opt/torrentspeedy-relay/relay.toml; }
if [ -f /opt/torrentspeedy-relay/relay.toml ]; then
    field 'access\.shared_token' token
    field hostname host
    field contact email
    running torrentspeedy-relay && echo "relay=on"
fi
state=/opt/torrentspeedy-loader/data/state.json
if [ -f "$state" ]; then
    echo "loader=$(running torrentspeedy-loader && docker exec torrentspeedy-loader torrentspeedy --data-dir /data id)"
    sed -n 's/^ *"owner": *"\([0-9a-f]*\)".*/owner=\1/p' "$state"
fi
if [ -n '{{HOST}}' ]; then
    getent ahostsv4 '{{HOST}}' | awk '{print "dns=" $1}' | sort -u
fi
ip -4 -o addr show scope global | awk '{split($4, a, "/"); print "ip=" a[1]}'
exit 0
