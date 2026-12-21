#!/bin/sh
# 在 Docker 里构建前端，并把自包含的 index.html 复制到服务端内嵌的位置。
# 生成的 crates/web/assets/index.html 不提交；第一次 cargo build 之前和改了前端之后都要运行它。
set -e
cd "$(dirname "$0")/ui"
docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp -v "$PWD":/app -w /app node:lts \
  sh -c "npm ci --no-audit --no-fund && npm run build"
mkdir -p ../../crates/web/assets
cp dist/index.html ../../crates/web/assets/index.html
