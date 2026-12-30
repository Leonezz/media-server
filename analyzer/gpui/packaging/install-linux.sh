#!/bin/sh
# The ZIP installs per user. The package builder stages the same desktop entry
# under a temporary root, keeping the final Exec path independent of staging.
set -eu
cd "$(dirname "$0")"
stage=
if [ "$#" -eq 0 ]; then
    bin="$HOME/.local/bin"
    data="${XDG_DATA_HOME:-$HOME/.local/share}"
elif [ "$#" -eq 2 ] && [ "$1" = --stage-deb ] && [ -n "$2" ]; then
    stage=$2
    bin=/usr/bin
    data=/usr/share
else
    echo "Usage: ./install.sh" >&2
    exit 2
fi
id=cc.zhuwenq.yams-analyzer
icons="$stage$data/icons/hicolor/256x256/apps"
docs="$stage$data/doc/yams-analyzer"
mkdir -p "$stage$bin" "$icons" "$stage$data/applications" "$docs"
install -m755 yams-analyzer "$stage$bin/yams-analyzer"
install -m644 Analyzer.png "$icons/$id.png"
install -m644 LICENSE.oxideav-h266 LICENSE.rav2d LICENSE.dav2d "$docs/"
# Desktop Entry Exec uses its own quoting, including %% for a literal percent.
exec_path=$(printf '%s' "$bin/yams-analyzer" | sed 's/[\\`"$]/\\\\&/g; s/%/%%/g')
cat > "$stage$data/applications/$id.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=YAMS Analyzer
Icon=$id
Exec="$exec_path" %F
StartupWMClass=$id
Terminal=false
Categories=AudioVideo;
EOF
printf 'Installed YAMS Analyzer at %s\n' "$stage$bin/yams-analyzer"
