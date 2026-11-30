#!/usr/bin/env bash
# Adds a .deb to the signed apt repository and regenerates its indexes.
#
# Usage: scripts/publish_apt.sh <repo-dir> <package.deb>
#
# Environment:
#   APT_SIGNING_KEY         ASCII-armored private signing key (required)
#   APT_SIGNING_PASSPHRASE  passphrase for that key (optional)
#   APT_KEEP_VERSIONS       how many versions to keep in the pool (default 5)
#
# Used by the publish-apt job in release.yml. The repo directory is the
# content of the `apt-repo` branch, which the docs workflow serves on GitHub
# Pages under /apt. Layout:
#
#   third-eye.gpg                                  public key (armored)
#   pool/main/t/third-eye-client/*.deb             packages
#   dists/stable/{Release,Release.gpg,InRelease}   signed indexes
#   dists/stable/main/binary-amd64/Packages{,.gz}
#
# Users add it with:
#   deb [signed-by=/usr/share/keyrings/third-eye.gpg] <pages-url>/apt stable main
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "Usage: $0 <repo-dir> <package.deb>" >&2
  exit 1
fi

REPO="$(readlink -f "$1")"
DEB="$(readlink -f "$2")"
KEEP="${APT_KEEP_VERSIONS:-5}"
SUITE="stable"
COMPONENT="main"

for tool in dpkg-deb dpkg-scanpackages apt-ftparchive gpg; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "Error: $tool not found (install dpkg-dev, apt-utils and gnupg)." >&2
    exit 1
  fi
done
if [[ -z "${APT_SIGNING_KEY:-}" ]]; then
  echo "Error: APT_SIGNING_KEY is not set." >&2
  exit 1
fi
if [[ ! -f "$DEB" ]]; then
  echo "Error: package not found at $DEB" >&2
  exit 1
fi

PKG="$(dpkg-deb --field "$DEB" Package)"
VERSION="$(dpkg-deb --field "$DEB" Version)"
ARCH="$(dpkg-deb --field "$DEB" Architecture)"

# Throwaway keyring so nothing leaks into the runner's ~/.gnupg.
GNUPGHOME="$(mktemp -d)"
export GNUPGHOME
trap 'rm -rf "$GNUPGHOME"' EXIT
printf '%s\n' "$APT_SIGNING_KEY" | gpg --batch --quiet --import
KEY_ID="$(gpg --batch --list-secret-keys --with-colons | awk -F: '/^sec/ {print $5; exit}')"
if [[ -z "$KEY_ID" ]]; then
  echo "Error: APT_SIGNING_KEY did not contain a secret key." >&2
  exit 1
fi
SIGN=(gpg --batch --yes --local-user "$KEY_ID" --digest-algo SHA512)
if [[ -n "${APT_SIGNING_PASSPHRASE:-}" ]]; then
  SIGN+=(--pinentry-mode loopback --passphrase "$APT_SIGNING_PASSPHRASE")
fi

# Add the package under its Debian-conventional name.
POOL="pool/$COMPONENT/${PKG:0:1}/$PKG"
mkdir -p "$REPO/$POOL"
install -m644 "$DEB" "$REPO/$POOL/${PKG}_${VERSION}_${ARCH}.deb"

# Keep only the newest versions so the Pages site stays small.
mapfile -t OLD < <(
  find "$REPO/$POOL" -name "${PKG}_*_${ARCH}.deb" -printf '%f\n' \
    | sed -E "s/^${PKG}_(.*)_${ARCH}\.deb$/\1/" \
    | sort -V -r \
    | tail -n +"$((KEEP + 1))"
)
for old in "${OLD[@]}"; do
  echo "Pruning $PKG $old"
  rm -f "$REPO/$POOL/${PKG}_${old}_${ARCH}.deb"
done

# Indexes. Paths in Packages are relative to the repo root.
BIN="dists/$SUITE/$COMPONENT/binary-$ARCH"
mkdir -p "$REPO/$BIN"
(cd "$REPO" && dpkg-scanpackages --multiversion --arch "$ARCH" pool > "$BIN/Packages")
gzip -9nkf "$REPO/$BIN/Packages"

# Drop the previous run's top-level files so Release doesn't list itself.
rm -f "$REPO/dists/$SUITE/"{Release,Release.gpg,InRelease}
(cd "$REPO/dists/$SUITE" && apt-ftparchive \
  -o APT::FTPArchive::Release::Origin="Third Eye" \
  -o APT::FTPArchive::Release::Label="Third Eye" \
  -o APT::FTPArchive::Release::Suite="$SUITE" \
  -o APT::FTPArchive::Release::Codename="$SUITE" \
  -o APT::FTPArchive::Release::Architectures="$ARCH" \
  -o APT::FTPArchive::Release::Components="$COMPONENT" \
  -o APT::FTPArchive::Release::Description="Third Eye desktop client" \
  release . > ../Release.tmp && mv ../Release.tmp Release)

"${SIGN[@]}" --clearsign -o "$REPO/dists/$SUITE/InRelease" "$REPO/dists/$SUITE/Release"
"${SIGN[@]}" --armor --detach-sign -o "$REPO/dists/$SUITE/Release.gpg" "$REPO/dists/$SUITE/Release"
gpg --batch --armor --export "$KEY_ID" > "$REPO/third-eye.gpg"

# Fail here rather than on users' machines if the signature is bad.
gpg --batch --quiet --verify "$REPO/dists/$SUITE/InRelease"

echo "Published $PKG $VERSION ($ARCH) to $REPO, signed by $KEY_ID"
