#!/bin/sh
# 在容器里起开发服务器，用无头 Chromium 打开展示页（/showcase.html），给每个故事截图。
# 用法：sh web/check.sh [输出目录]，默认 /tmp/filestore-ui-check。
# 第一次会构建一个本地镜像（filestore-ui-check），之后直接复用。不改仓库里的文件。
set -e
here="$(cd "$(dirname "$0")" && pwd)"
out="$(mkdir -p "${1:-/tmp/filestore-ui-check}" && cd "${1:-/tmp/filestore-ui-check}" && pwd)"
docker image inspect filestore-ui-check >/dev/null 2>&1 || docker build -t filestore-ui-check "$here/check"
docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp \
  -v "$here/ui":/app:ro -v "$here/check":/check:ro -v "$out":/out -w /tmp filestore-ui-check \
  sh -c 'cp -r /app /tmp/work && cd /tmp/work && (npx vite --host 127.0.0.1 --port 5173 >/tmp/vite.log 2>&1 &) && node /check/shoot.mjs /out'
