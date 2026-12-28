#!/bin/sh
# Builds the module and tests it in coreX's Angie image:
#   scripts/test.sh [pytest args]
#
#   NGINX_XNGIN   checkout of nginx-xngin (default: next to this one), whose
#                 test agent is needed for the tests with an agent
set -eu
cd "$(dirname "$0")/.."
. scripts/common.sh
XNGIN=$(cd "${NGINX_XNGIN:-../nginx-xngin}/test/harness" && pwd)

docker build $CONTEXTS --target test -t nginx-recode-test .
exec docker run --rm --init -v "$PWD/tests:/tests:ro" \
	-v "$XNGIN:/xngin:ro" nginx-recode-test "${@:-/tests}"
