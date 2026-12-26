# FileStore 的容器镜像。在仓库根目录构建：docker build -f container/Dockerfile -t filestore .
# 怎么用见 docs/guide/container.md。

FROM node:lts-trixie-slim AS ui
WORKDIR /src/web/ui
COPY web/ui/package.json web/ui/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/ui ./
RUN npm run build

FROM rust:1-slim-trixie AS build
# zstd、SQLite、BLAKE3 的 C 代码要用 C 编译器。
RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev pkg-config
WORKDIR /src
COPY . .
COPY --from=ui /src/web/ui/dist/index.html crates/web/assets/index.html
RUN cargo build --release --locked -p filestore-cli

FROM debian:trixie-slim
LABEL org.opencontainers.image.source=https://github.com/xinxiaotech/FileStore \
  org.opencontainers.image.description="FileStore：把多个存储位置合成一个文件系统" \
  org.opencontainers.image.licenses=MIT
# fuse3：挂载要用它的 fusermount3。user_allow_other：普通用户运行时也能让别的用户用挂载。
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates fuse3 \
  && rm -rf /var/lib/apt/lists/* \
  && echo user_allow_other >> /etc/fuse.conf
COPY --from=build /src/target/release/filestore /usr/local/bin/
COPY LICENSE licenses/THIRD-PARTY-LICENSES.txt /usr/share/doc/filestore/
# 要留下来的都在 /data：元数据库、本机配置、主密钥。必须映射到宿主机上，否则删掉容器就没了。
ENV FILESTORE_DB=/data/fs.db FILESTORE_CONFIG_DIR=/data/config
EXPOSE 8080
ENTRYPOINT ["filestore"]
CMD ["serve", "--listen", "0.0.0.0:8080"]
