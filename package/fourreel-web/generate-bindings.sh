#!/bin/sh
# Development only. Check in the generated module so firmware builds need no Clang.
set -eu
cd "$(dirname "$0")"
bindgen ../fourreel-vision/protocol.h \
    --allowlist-var 'VISION_.*|DEPTH_W|DEPTH_H' --allowlist-type 'Vision.*' \
    --generate-cstr --no-layout-tests --no-doc-comments \
    --with-derive-custom-struct '.*=bytemuck::Pod,bytemuck::Zeroable' \
    -o src/protocol.rs
