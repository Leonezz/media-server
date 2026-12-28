#!/bin/sh
# Build a pinned shared imquic and the raw MoQ demos in a new directory.
# No system-wide installs. See run.py for prerequisites and the loopback test.
set -eu
mkdir "${1:?usage: sh build-imquic.sh NEW_DIRECTORY}"
cd "$1"
jobs=${JOBS:-3}

fetch_source() {
    curl -fsSL --retry 3 "https://codeload.github.com/$1/tar.gz/$2" -o source.tgz
    python3 -c 'import hashlib, sys
if hashlib.sha256(open("source.tgz", "rb").read()).hexdigest() != sys.argv[1]:
    raise SystemExit("Unexpected archive digest for " + sys.argv[2])' "$3" "$1"
    mkdir -p "$4"
    tar -xzf source.tgz -C "$4" --strip-components=1
    rm source.tgz
}

fetch_source meetecho/imquic 134ccba28182456d3a2ee999b3b73733da76f2cb \
    7a25f91e009a4501de095ee6276f63a4dea6f8fd7253165f628fdcaf5e4f5eae .
fetch_source private-octopus/picoquic 2c0fc2b03d9e0736d5f580c074a4fff3eebf5be8 \
    bf0f113f6476007e012e244d021ba1bdccba63e82143e6fd048bb955f05414a7 picoquic
fetch_source h2o/picotls e446233b4100ebcdec60901c05bfb7f4cd369c5d \
    e59194fb970484377ac5c7e39522bbb4103b1e0721d6c409d7b45bb34f8a6f49 picotls
fetch_source h2o/picotest a99858e0c33b97b24cd09ceae729f2be33ec01e1 \
    f3c42d988c8cd1af24dee2e66ce832f3e257bb7766e34167499954c1604c82c0 picotls/deps/picotest

if [ "$(uname -s)" = Darwin ] && command -v brew >/dev/null; then
    export OPENSSL_ROOT_DIR="${OPENSSL_ROOT_DIR:-$(brew --prefix openssl@3)}"
    export PKG_CONFIG_PATH="$OPENSSL_ROOT_DIR/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
    export CPPFLAGS="-I$OPENSSL_ROOT_DIR/include ${CPPFLAGS:-}"
    export LDFLAGS="-L$OPENSSL_ROOT_DIR/lib ${LDFLAGS:-}"
    export LIBTOOLIZE=glibtoolize
fi

cmake -S picoquic -B picoquic -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DCMAKE_POLICY_VERSION_MINIMUM=3.5 -DPICOQUIC_FETCH_PTLS=ON \
    -DFETCHCONTENT_SOURCE_DIR_PICOTLS="$PWD/picotls" -DWITH_DTRACE=OFF \
    -DBUILD_TESTING=OFF -Dpicoquic_BUILD_TESTS=OFF -DBUILD_PICO_SIM=OFF \
    -DBUILD_DEMO=OFF -DBUILD_LOGREADER=OFF -DBUILD_PQBENCH=OFF
cmake --build picoquic --parallel "$jobs" --target picohttp-core picoquic-log \
    picoquic-core picotls-core picotls-openssl picotls-minicrypto
sh autogen.sh
./configure --enable-moq-examples --prefix="$PWD/prefix"
make -C src -j"$jobs" libimquic.la
make -C examples -j"$jobs" imquic-moq-sub imquic-moq-pub imquic-moq-relay
