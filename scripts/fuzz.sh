#!/bin/sh
# Feeds damaged files to the image library:
#   scripts/fuzz.sh [seconds] [processes]
# What it finds is kept in build/fuzz.
set -eu
cd "$(dirname "$0")/.."
docker build -q -f image/fuzz/Dockerfile -t nginx-recode-fuzz .
mkdir -p build/fuzz
exec docker run --rm --init --memory 6g -v "$PWD/build/fuzz:/found" nginx-recode-fuzz sh -c "
	mkdir /corpus && cd /tmp &&
	/convert /corpus /seeds -max_total_time=${1:-50} -fork=${2:-6} -max_len=20000 \
		-timeout=10 -rss_limit_mb=1024 -artifact_prefix=/found/ 2>&1 | tail -n 25"
