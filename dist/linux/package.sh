#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo_root"

PACKAGE_VERSION=$(cargo metadata --no-deps --locked --format-version 1 |
    jq -er '.packages[] | select(.name == "unravel") | .version')
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
export PACKAGE_VERSION SOURCE_DATE_EPOCH LC_ALL=C

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/packages"

nfpm=${NFPM:-}
if [[ -z $nfpm ]]; then
    if [[ $(uname -s)-$(uname -m) != Linux-x86_64 ]]; then
        echo 'Set NFPM to the absolute path to nFPM for this build host.' >&2
        exit 1
    fi

    nfpm_version=2.49.0
    nfpm_archive="nfpm_${nfpm_version}_Linux_x86_64.tar.gz"
    nfpm_sha256=2afaa5ffb5e3493402e31e7c67a5a1fb42133e3f66fc315ca0051934125561c7
    (
        cd "$work"
        curl --proto '=https' --tlsv1.2 -fsSL \
            "https://github.com/goreleaser/nfpm/releases/download/v${nfpm_version}/${nfpm_archive}" \
            -o "$nfpm_archive"
        printf '%s  %s\n' "$nfpm_sha256" "$nfpm_archive" > "$nfpm_archive.sha256"
        sha256sum -c "$nfpm_archive.sha256"
        tar -xzf "$nfpm_archive" nfpm
    )
    nfpm="$work/nfpm"
fi

while read -r target package_arch deb_arch rpm_arch apk_arch; do
    stage="$work/$package_arch"
    mkdir "$stage"
    tar -xzf "target/distrib/unravel-$target.tar.gz" --strip-components=1 -C "$stage"

    (
        cd "$stage"
        export PACKAGE_ARCH="$package_arch"
        config="$repo_root/dist/linux/nfpm.yaml"
        "$nfpm" package --config "$config" --packager deb --target "$work/packages/unravel-$deb_arch.deb"
        "$nfpm" package --config "$config" --packager rpm --target "$work/packages/unravel-$rpm_arch.rpm"
        "$nfpm" package --config "$config" --packager apk --target "$work/packages/unravel-alpine-$apk_arch.apk"
    )
done <<'TARGETS'
x86_64-unknown-linux-musl amd64 amd64 x86_64 x86_64
aarch64-unknown-linux-musl arm64 arm64 aarch64 aarch64
armv7-unknown-linux-musleabihf arm7 armhf armv7hl armv7
TARGETS

(cd "$work/packages" && sha256sum -- *.deb *.rpm *.apk > packages.sha256)
mkdir -p target/linux-packages
mv "$work/packages/"* target/linux-packages/
