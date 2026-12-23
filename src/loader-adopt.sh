# Передаёт работающий загрузчик другой программе. Ключ сервера и скачанное остаются, прежние права пропадают.
docker exec -i torrentspeedy-loader torrentspeedy --data-dir /data serve --init <<'SETUP'
{{SETUP}}
SETUP
