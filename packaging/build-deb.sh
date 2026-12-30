#!/bin/sh
# usage: packaging/build-deb.sh [arm64|amd64]    The package lands in out/.
set -eu
arch=${1:-arm64}
cd "$(dirname "$0")/.."
docker build -q -t ampd-deb packaging >/dev/null
mkdir -p out target/deb-home
exec docker run --rm -u "$(id -u):$(id -g)" -e HOME=/work/ampd/target/deb-home -e CARGO_HOME=/work/ampd/target/deb-home/cargo \
    -e DEB_BUILD_OPTIONS="noautodbgsym nocheck" -e DEB_BUILD_PROFILES="cross nocheck" \
    --tmpfs /work:mode=1777 -v "$PWD:/work/ampd" -w /work/ampd ampd-deb sh -ec '
        dpkg-buildpackage --build=binary --host-arch="$1" --no-check-builddeps -us -uc
        mv ../*.deb out/
        lintian --no-tag-display-limit out/*_"$1".deb || true' - "$arch"
