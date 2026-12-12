#!/bin/bash
# Build .deb for treeql (treeqld + treeql).
# Usage: ./scripts/build-deb.sh [version]
# Default version: from crates/cli/Cargo.toml
set -euo pipefail

cd "$(dirname "$0")/.."

VERSION="${1:-$(grep '^version' crates/cli/Cargo.toml | head -1 | cut -d'"' -f2)}"
ARCH="amd64"
PKG="treeql_${VERSION}_${ARCH}"

echo "==> Building treeql ${VERSION} (${ARCH})"

# 1. Release build
cargo build --release -p treeql-server -p treeql-cli

# 2. Directory structure
rm -rf "dist/${PKG}"
mkdir -p "dist/${PKG}/DEBIAN"
mkdir -p "dist/${PKG}/usr/bin"
mkdir -p "dist/${PKG}/lib/systemd/system"
mkdir -p "dist/${PKG}/etc/treeql"
mkdir -p "dist/${PKG}/var/lib/treeql"
mkdir -p "dist/${PKG}/usr/share/doc/treeql"

# 3. Binaries
cp target/release/treeqld "dist/${PKG}/usr/bin/"
cp target/release/treeql  "dist/${PKG}/usr/bin/"
chmod 755 "dist/${PKG}/usr/bin/treeqld" "dist/${PKG}/usr/bin/treeql"

# 4. systemd unit
cat > "dist/${PKG}/lib/systemd/system/treeqld.service" <<'EOF'
[Unit]
Description=TreeQL database server
After=network.target

[Service]
Type=simple
User=treeql
Group=treeql
WorkingDirectory=/var/lib/treeql
ExecStart=/usr/bin/treeqld --db /var/lib/treeql/data.db --http 127.0.0.1:8080
Restart=on-failure
RestartSec=5
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
EOF

# 5. Config
cat > "dist/${PKG}/etc/treeql/treeqld.conf" <<'EOF'
# TreeQL configuration.
# Currently the systemd unit hardcodes paths; this file is reserved for future use.
TREEQLD_DB=/var/lib/treeql/data.db
TREEQLD_HTTP=127.0.0.1:8080
TREEQLD_TCP=127.0.0.1:5433
EOF
cat > "dist/${PKG}/DEBIAN/conffiles" <<'EOF'
/etc/treeql/treeqld.conf
EOF

# 6. postinst — create user, fix perms, enable service
cat > "dist/${PKG}/DEBIAN/postinst" <<'EOF'
#!/bin/bash
set -e

if ! getent passwd treeql > /dev/null; then
    useradd --system --home /var/lib/treeql --shell /usr/sbin/nologin treeql
fi
chown -R treeql:treeql /var/lib/treeql

systemctl daemon-reload || true
systemctl enable treeqld.service || true

echo ""
echo "TreeQL installed. To start:"
echo "  sudo systemctl start treeqld"
echo "  sudo systemctl status treeqld"
echo "  journalctl -u treeqld -f"
echo "HTTP API: http://127.0.0.1:8080"
echo ""
EOF
chmod 755 "dist/${PKG}/DEBIAN/postinst"

# 7. prerm — stop and disable on remove
cat > "dist/${PKG}/DEBIAN/prerm" <<'EOF'
#!/bin/bash
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    systemctl stop treeqld.service || true
    systemctl disable treeqld.service || true
fi
EOF
chmod 755 "dist/${PKG}/DEBIAN/prerm"

# 8. postrm — clean data on purge
cat > "dist/${PKG}/DEBIAN/postrm" <<'EOF'
#!/bin/bash
set -e
if [ "$1" = "purge" ]; then
    rm -rf /var/lib/treeql
    rm -rf /etc/treeql
fi
systemctl daemon-reload || true
EOF
chmod 755 "dist/${PKG}/DEBIAN/postrm"

# 9. control
INSTALLED_SIZE=$(du -sk "dist/${PKG}" | cut -f1)
cat > "dist/${PKG}/DEBIAN/control" <<EOF
Package: treeql
Version: ${VERSION}
Section: database
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Maintainer: Alexey K <camezalex@users.noreply.github.com>
Description: Lightweight SQL database with MVCC and HTTP API
 TreeQL is an educational SQL database written in Rust.
 Features: MVCC (snapshot isolation), WAL, B-tree, AUTO_INCREMENT,
 GROUP BY/HAVING, LIMIT/OFFSET, logical dumps, HTTP API for FastAPI.
EOF

# 10. changelog
cat > "dist/${PKG}/usr/share/doc/treeql/changelog" <<EOF
treeql (${VERSION}) unstable; urgency=medium

  * Release ${VERSION}. See https://github.com/camezalex/treeql/releases

 -- Alexey K <camezalex@users.noreply.github.com>  $(date -R)
EOF
gzip -9 "dist/${PKG}/usr/share/doc/treeql/changelog"

# 11. Build .deb
dpkg-deb --build --root-owner-group "dist/${PKG}"
echo ""
echo "==> Built: dist/${PKG}.deb"
ls -la "dist/${PKG}.deb"