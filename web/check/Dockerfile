# 界面检查用的镜像：Node、无头 Chromium、中文字体和 puppeteer-core。装一次，之后每次检查直接用。
FROM node:lts
RUN apt-get update -qq \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq chromium fonts-noto-cjk \
 && rm -rf /var/lib/apt/lists/*
RUN mkdir /tools && cd /tools && npm init -y >/dev/null && npm i puppeteer-core --no-audit --no-fund
ENV NODE_PATH=/tools/node_modules
