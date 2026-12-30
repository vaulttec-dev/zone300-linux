#!/bin/sh
# Збирає програму й встановлює її для поточного користувача. Root не потрібен.
set -eu
cd "$(dirname "$0")"

for tool in cargo pactl parec wpctl hcitool journalctl; do
    command -v "$tool" >/dev/null || { echo "Немає $tool" >&2; exit 1; }
done
cargo build --release --locked

bin="$HOME/.local/bin/zone300"
units="$HOME/.config/systemd/user"
pulse="$HOME/.config/pipewire/pipewire-pulse.conf.d"
voice="$HOME/.config/wireplumber/wireplumber.conf.d"
menu="$HOME/.local/share/applications"

mkdir -p "$units" "$pulse" "$voice" "$menu"
install -D target/release/zone300 "$bin"
cp systemd/zone300.service "$units/"
sed "s|@BIN@|$bin|" desktop/dev.vaulttec.zone300.desktop > "$menu/dev.vaulttec.zone300.desktop"

if ! cmp -s config/50-chrome-no-mic-agc.conf "$pulse/50-chrome-no-mic-agc.conf"; then
    cp config/50-chrome-no-mic-agc.conf "$pulse/"
    echo "Правило для Chrome запрацює після: systemctl --user restart pipewire-pulse"
fi
if ! cmp -s config/50-zone300-voice-buffer.conf "$voice/50-zone300-voice-buffer.conf"; then
    cp config/50-zone300-voice-buffer.conf "$voice/"
    echo "Запас голосу проти обривань запрацює після: systemctl --user restart wireplumber"
fi

aac/install.sh || echo "Кодек AAC не додано, навушники й далі працюватимуть через SBC" >&2

systemctl --user daemon-reload
systemctl --user enable zone300.service
systemctl --user restart zone300.service
echo "Готово. Вікно налаштувань — «Zone 300» у меню програм, перевірка служби: zone300 status"
