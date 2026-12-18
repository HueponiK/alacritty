#!/bin/bash
# Stage this checkout in a writable Gentoo overlay without installing the package.
set -euo pipefail

cd "$(dirname "$0")/../../.."
root=$PWD
repo=$(portageq get_repo_path / "${1:-local}")
if [[ -z "$repo" || "$repo" == "$(portageq get_repo_path / gentoo)" ]]; then
    echo "Select a local overlay, not the Gentoo repository." >&2
    exit 1
fi
distdir=$(portageq envvar DISTDIR)
package=alacritty-0.18.0_pre
destination=$repo/gui-terms/alacritty
archive=$package-plasma.tar.gz

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/$package/.cargo"
# Include new, uncommitted source files, but not target/, .git/ or local runtime data.
cp -a Cargo.{toml,lock} LICENSE-* CHANGELOG.md README.md alacritty{,_config,_config_derive,_terminal} \
    extra scripts "$work/$package/"
(
    cd "$work/$package"
    # --quiet suppresses the source mappings, including pinned Git dependencies.
    cargo vendor --locked --versioned-dirs vendor > .cargo/config.toml
    test -s .cargo/config.toml
)
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -C "$work" \
    -I 'gzip -n -1' -cf "$work/$archive" "$package"
install -m 0644 "$work/$archive" "$distdir/$archive"
install -Dm644 "$root/extra/linux/gentoo/$package.ebuild" "$destination/$package.ebuild"
ebuild --force "$destination/$package.ebuild" manifest
