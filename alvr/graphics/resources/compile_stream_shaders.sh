#!/bin/sh
# Run with GLSLC pointing at the Android NDK shader-tools/<host>/glslc.
set -eu
cd "$(dirname "$0")"
GLSLC=${GLSLC:-glslc}
for stage in vert frag; do
    "$GLSLC" --target-env=vulkan1.0 -O -o "stream.$stage.spv" "stream.$stage"
done
