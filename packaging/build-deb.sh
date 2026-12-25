#!/bin/bash
# Build a .deb package for nirc-rs. Run from anywhere; output goes to
# target/deb/. The version comes from Cargo.toml.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(dpkg --print-architecture 2>/dev/null || echo amd64)"
OUT="$ROOT/target/deb"
STAGE="$OUT/nirc-rs_${VERSION}_${ARCH}"

cargo build --release

rm -rf "${STAGE:?}"
install -d "$STAGE/DEBIAN"
sed -e "s/^Version: .*/Version: ${VERSION}/" -e "s/^Architecture: .*/Architecture: ${ARCH}/" \
    packaging/debian/DEBIAN/control > "$STAGE/DEBIAN/control"
install -Dm755 target/release/nirc-rs "$STAGE/usr/bin/nirc-rs"
install -Dm644 man/man1/nirc.1 "$STAGE/usr/share/man/man1/nirc.1"
gzip -9n "$STAGE/usr/share/man/man1/nirc.1"
install -Dm644 LICENSE "$STAGE/usr/share/doc/nirc-rs/copyright"
for doc in README.md QUICKSTART.md NOTICES.md; do
    install -Dm644 "$doc" "$STAGE/usr/share/doc/nirc-rs/$doc"
    gzip -9n "$STAGE/usr/share/doc/nirc-rs/$doc"
done

dpkg-deb --root-owner-group --build "$STAGE" "$OUT/nirc-rs_${VERSION}_${ARCH}.deb"
echo "Package: $OUT/nirc-rs_${VERSION}_${ARCH}.deb"
