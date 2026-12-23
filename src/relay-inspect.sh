# Ничего не меняет: показывает установленный relay, адреса домена и самого сервера.
config=/opt/torrentspeedy-relay/relay.toml
if [ -f "$config" ]; then
    sed -n 's/^access\.shared_token = \["\(.*\)"\]$/token=\1/p; s/^hostname = \["\(.*\)"\]$/host=\1/p' "$config"
fi
getent ahostsv4 '{{HOST}}' | awk '{print "dns=" $1}' | sort -u
ip -4 -o addr show scope global | awk '{split($4, a, "/"); print "ip=" a[1]}'
exit 0
