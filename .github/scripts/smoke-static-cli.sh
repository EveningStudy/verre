#!/usr/bin/env bash
# Checks that a Linux CLI build is fully static and serves its health endpoint on Alpine (musl).
set -euo pipefail

bin=$(realpath "$1")
file "$bin"
if ! file "$bin" | grep -Eq 'statically linked|static-pie linked'; then
  echo "Expected a statically linked binary" >&2
  exit 1
fi

docker run --rm -v "$bin:/usr/local/bin/verre:ro" alpine:3.22 sh -euc '
  verre --version
  export VERRE_HOME=/tmp/verre HOME=/tmp/home
  mkdir -p "$HOME"
  verre serve --port 47600 >/tmp/serve.log 2>&1 &
  pid=$!
  for _ in $(seq 1 100); do
    if wget -qO- http://127.0.0.1:47600/api/health 2>/dev/null | grep -q "\"ok\":true"; then
      kill "$pid"
      echo "health ok"
      exit 0
    fi
    sleep 0.2
  done
  cat /tmp/serve.log
  exit 1
'
