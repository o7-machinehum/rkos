#!/bin/sh
set -eu

board=$(dirname "$0")

# Only use release tags from RKOS's own history.
if description=$(git -C "$board" describe --tags --first-parent --exclude='*/*' --long --abbrev=12 HEAD 2>/dev/null); then
	tag_and_distance=${description%-g*}
	version=${tag_and_distance%-*}
	if [ "${tag_and_distance##*-}" != 0 ]; then
		version="$version-rc-${description##*-g}"
	fi
else
	revision=$(git -C "$board" rev-parse --short=12 HEAD)
	version="0-rc-$revision"
fi
case "$version" in
	''|*[!a-zA-Z0-9._~^+-]*)
		printf 'Invalid VERSION_ID for /etc/os-release: %s\n' "$version" >&2
		exit 1
		;;
esac
cat > "$1/usr/lib/os-release" <<EOF
NAME=rkl-os
VERSION="$version"
ID=rkl-os
VERSION_ID=$version
PRETTY_NAME="rkl-os $version"
EOF

support/scripts/genimage.sh -c "$board/norflash.cfg"
install -D -m 0644 "$BINARIES_DIR/norflash.img" "$1/boot/norflash.img"
