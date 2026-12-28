#!/bin/sh
# Builds the module for coreX's Angie:
#   scripts/build.sh  -> build/ngx_http_recode_module.so
#
#   COREX_PLAT    checkout of corex-plat (default: next to this one)
#   ANGIE_IMAGE   the image to load the module in
#
# The first run compiles AWS-LC and Angie, which takes a while. Remove the image
# corex-angie-build:local after a change to corex-plat's angie/Dockerfile.
set -eu
cd "$(dirname "$0")/.."
. scripts/common.sh

docker build $CONTEXTS --target module -o build .
ls -l build/ngx_http_recode_module.so
