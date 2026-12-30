#!/bin/sh
# Додає в PipeWire кодек AAC, якого немає в Ubuntu і Pop!_OS. Root не потрібен.
#
# AAC займає вдвічі менше радіоканалу, ніж SBC, тож у режимі «Якісний звук разом із мікрофоном»
# губиться менше голосу. Код кодека береться з тієї самої версії PipeWire, яка встановлена.
set -eu
cd "$(dirname "$0")"

codecs="$HOME/.local/lib/zone300/spa-0.2"
unit="$HOME/.config/systemd/user/wireplumber.service.d/50-zone300-aac.conf"
rule="$HOME/.config/wireplumber/wireplumber.conf.d/50-zone300-aac.conf"
version=$(pkg-config --modversion libpipewire-0.3)
system=$(pkg-config --variable=plugindir libspa-0.2)

if [ -e "$system/bluez5/libspa-codec-bluez5-aac.so" ]; then
    echo "AAC уже є в системі"
    exit
fi
[ "$(cat "$codecs/version" 2>/dev/null)" = "$version" ] && [ -e "$unit" ] && cmp -s aac.conf "$rule" && exit

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/src" "$tmp/deb" "$tmp/root" "$tmp/out"

source="https://gitlab.freedesktop.org/pipewire/pipewire/-/raw/$version/spa/plugins/bluez5"
for file in a2dp-codec-aac.c media-codecs.c media-codecs.h a2dp-codec-caps.h bap-codec-caps.h rtp.h; do
    curl -sSfL --max-time 30 -o "$tmp/src/$file" "$source/$file"
done
(cd "$tmp/deb" && apt-get -q download libfdk-aac2 libfdk-aac-dev libbluetooth-dev >/dev/null)
for deb in "$tmp"/deb/*.deb; do dpkg-deb -x "$deb" "$tmp/root"; done

fdk=$(find "$tmp/root" -name 'libfdk-aac.so.2.*' -type f)
cp "$fdk" "$tmp/out/libfdk-aac.so.2"
# shellcheck disable=SC2046 # кілька прапорців
gcc -O2 -fPIC -shared -DCODEC_PLUGIN -D_GNU_SOURCE $(pkg-config --cflags libspa-0.2) \
    -I"$tmp/root/usr/include" -o "$tmp/out/libspa-codec-bluez5-aac.so" \
    "$tmp/src/a2dp-codec-aac.c" "$tmp/src/media-codecs.c" \
    "$tmp/out/libfdk-aac.so.2" -Wl,-rpath,"\$ORIGIN" -lm

mkdir -p "$codecs/bluez5" "$(dirname "$unit")" "$(dirname "$rule")"
install -t "$codecs/bluez5" "$tmp"/out/*
echo "$version" > "$codecs/version"
cp aac.conf "$rule"
cat > "$unit" <<EOF
# Кодек AAC для навушників. Скасувати: видалити цей файл, потім
# systemctl --user daemon-reload && systemctl --user restart wireplumber
[Service]
Environment=SPA_PLUGIN_DIR=$codecs:$system
EOF
echo "Кодек AAC запрацює після: systemctl --user daemon-reload && systemctl --user restart wireplumber"
