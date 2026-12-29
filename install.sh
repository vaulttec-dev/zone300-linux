#!/bin/sh
# Встановлює службу для поточного користувача. Root не потрібен.
set -eu
cd "$(dirname "$0")"

for tool in /usr/bin/python3 pactl wpctl hcitool journalctl; do
    command -v "$tool" >/dev/null || { echo "Немає $tool" >&2; exit 1; }
done
/usr/bin/python3 -c 'import gi, tomllib' || { echo "Потрібні python3-gi і Python 3.11+" >&2; exit 1; }

app="$HOME/.local/share/zone300"
bin="$HOME/.local/bin"
units="$HOME/.config/systemd/user"
pulse="$HOME/.config/pipewire/pipewire-pulse.conf.d"

mkdir -p "$app/zone300" "$bin" "$units" "$pulse"
cp zone300/*.py "$app/zone300/"
cp systemd/zone300.service "$units/"
cat > "$bin/zone300" <<EOF
#!/bin/sh
PYTHONPATH="$app" exec /usr/bin/python3 -m zone300 "\$@"
EOF
chmod +x "$bin/zone300"

if ! cmp -s config/50-chrome-no-mic-agc.conf "$pulse/50-chrome-no-mic-agc.conf"; then
    cp config/50-chrome-no-mic-agc.conf "$pulse/"
    echo "Правило для Chrome запрацює після: systemctl --user restart pipewire-pulse"
fi

systemctl --user daemon-reload
systemctl --user enable zone300.service
systemctl --user restart zone300.service
echo "Готово. Перевірка: zone300 status"
