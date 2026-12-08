#!/bin/sh
# SPDX-License-Identifier: MIT
set -eu

src_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
build_dir=${1:-/tmp/apple-dcp-hdr-build}
protocols=$(pkg-config --variable=pkgdatadir wayland-protocols)
mkdir -p "$build_dir"

generate()
{
	wayland-scanner client-header "$protocols/$1" \
		"$build_dir/$2-client-protocol.h"
	wayland-scanner private-code "$protocols/$1" \
		"$build_dir/$2-protocol.c"
}

generate stable/xdg-shell/xdg-shell.xml xdg-shell
generate unstable/linux-dmabuf/linux-dmabuf-unstable-v1.xml linux-dmabuf
generate staging/color-management/color-management-v1.xml color-management

# pkg-config emits compiler arguments, which intentionally undergo splitting.
"${CC:-cc}" -O2 -Wall -Wextra -I"$build_dir" \
	$(pkg-config --cflags wayland-client libdrm) "$src_dir/wayland-hdr.c" \
	"$build_dir/xdg-shell-protocol.c" "$build_dir/linux-dmabuf-protocol.c" \
	"$build_dir/color-management-protocol.c" -o "$build_dir/wayland-hdr" \
	$(pkg-config --libs wayland-client libdrm) -lm
printf 'Built %s/wayland-hdr\n' "$build_dir"
