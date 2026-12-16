#!/bin/sh
# Install only for this user. The executable remains writable for verified OTA.
set -eu
cd "$(dirname "$0")"
bin="$HOME/.local/bin"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
id=cc.zhuwenq.yams-analyzer
icons="$data/icons/hicolor/256x256/apps"
mkdir -p "$bin" "$icons" "$data/applications"
install -m755 yams-analyzer "$bin/yams-analyzer"
install -m644 Analyzer.png "$icons/$id.png"
# Desktop Entry Exec uses its own quoting, including %% for a literal percent.
exec_path=$(printf '%s' "$bin/yams-analyzer" | sed 's/[\\`"$]/\\\\&/g; s/%/%%/g')
cat > "$data/applications/$id.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=YAMS Analyzer
Icon=$id
Exec="$exec_path" %F
StartupWMClass=$id
Terminal=false
Categories=AudioVideo;
EOF
printf 'Installed YAMS Analyzer at %s\n' "$bin/yams-analyzer"
