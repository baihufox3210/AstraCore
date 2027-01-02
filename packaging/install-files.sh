#!/bin/sh
# Stage AstraCore's files under a destination root for a distribution package.
#
#   packaging/install-files.sh <destdir> [target-dir]
#
# <destdir> is the package root (e.g. $pkgdir); [target-dir] holds the release binaries
# (default: target/release). PREFIX (default /usr) and the package name used for the
# license and documentation directories (PKGNAME, default astracore) can be overridden.
# Run from anywhere; paths are resolved against the repository root. For installing on
# a running system without a package, use `astra-helper install` instead.
set -eu

destdir=${1:?usage: install-files.sh <destdir> [target-dir]}
repo=$(cd "$(dirname "$0")/.." && pwd)
release=$(cd "${2:-$repo/target/release}" && pwd)
prefix=${PREFIX:-/usr}
pkgname=${PKGNAME:-astracore}
root="$destdir$prefix"

install -Dm755 "$release/astra" "$release/astrad" "$release/astra-helper" -t "$root/bin/"

systemd="$repo/packaging/systemd"
install -dm755 "$root/lib/systemd/system"
sed -e "s|@BINDIR@|$prefix/bin|g" -e 's|@CONFIG@|/etc/astracore/astrad.json|g' \
    "$systemd/astrad.service.in" > "$root/lib/systemd/system/astrad.service"
chmod 644 "$root/lib/systemd/system/astrad.service"
install -Dm644 "$systemd/astracore.sysusers" "$root/lib/sysusers.d/astracore.conf"
install -Dm644 "$systemd/astracore-modules.conf" "$root/lib/modules-load.d/astracore.conf"

astra="$release/astra"
install -dm755 "$root/share/bash-completion/completions" "$root/share/zsh/site-functions" \
    "$root/share/fish/vendor_completions.d" "$root/share/man/man1"
"$astra" completions bash > "$root/share/bash-completion/completions/astra"
"$astra" completions zsh > "$root/share/zsh/site-functions/_astra"
"$astra" completions fish > "$root/share/fish/vendor_completions.d/astra.fish"
"$astra" manpages "$root/share/man/man1"
chmod 644 "$root/share/man/man1/"*.1

install -Dm644 "$repo/LICENSE" -t "$root/share/licenses/$pkgname/"
install -Dm644 "$repo/README.md" "$repo/CHANGELOG.md" -t "$root/share/doc/$pkgname/"
if [ -d "$repo/docs" ]; then
    install -dm755 "$root/share/doc/$pkgname/docs"
    install -m644 "$repo/docs/"*.md "$root/share/doc/$pkgname/docs/"
fi
