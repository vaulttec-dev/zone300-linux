#!/bin/sh
# Прибирає службу. Журнал і налаштування лишаються, їхні шляхи друкуються наприкінці.
set -eu
systemctl --user disable --now zone300.service 2>/dev/null || true
rm -f "$HOME/.config/systemd/user/zone300.service" "$HOME/.local/bin/zone300"
rm -f "$HOME/.local/share/applications/dev.vaulttec.zone300.desktop"
rm -f "$HOME/.config/pipewire/pipewire-pulse.conf.d/50-chrome-no-mic-agc.conf"
rm -f "$HOME/.config/wireplumber/wireplumber.conf.d/50-zone300-voice-buffer.conf"
rm -f "$HOME/.config/wireplumber/wireplumber.conf.d/50-zone300-aac.conf"
rm -f "$HOME/.config/systemd/user/wireplumber.service.d/50-zone300-aac.conf"
rm -rf "$HOME/.local/lib/zone300"
systemctl --user daemon-reload
echo "Прибрано. Лишилися: ~/.local/state/zone300 (журнал) і ~/.config/zone300 (налаштування)."
echo "Правила для Chrome, голосу й кодека AAC перестануть діяти після: systemctl --user restart wireplumber pipewire-pulse"
