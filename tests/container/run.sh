#!/bin/bash
# 用真的 Docker 试一遍 container/ 里的镜像和 compose 文件。需要 Linux、Docker、curl 和 /dev/fuse。
# 先构建镜像：docker build -f container/Dockerfile -t filestore .
# 用法：tests/container/run.sh        临时目录建在 /tmp（较新的 Ubuntu 不让挂载到 /var/tmp 下面），做完删掉
set -euo pipefail
cd "$(dirname "$0")/../../container"

T="$(mktemp -d /tmp/filestore-container.XXXXXX)"
export COMPOSE_PROJECT_NAME=filestore-test FILESTORE_IMAGE=filestore
export FILESTORE_USER="$(id -u):$(id -g)" FILESTORE_AUTH=me:secret FILESTORE_LISTEN=127.0.0.1:18080
export FILESTORE_DATA="$T/data" FILESTORE_DISKS="$T/disks" FILESTORE_MOUNTS="$T/mounts"
chmod 755 "$T"
mkdir -p "$T/data" "$T/disks/d1" "$T/disks/usb" "$T/mounts/files"
URL=http://127.0.0.1:18080
COMPOSE="docker compose --env-file /dev/null -f compose.yaml"

step() { echo "== $*"; }
fail() { echo "失败：$*" >&2; $COMPOSE logs --tail 30 >&2 || true; exit 1; }
api() { curl -sS --max-time 20 -u "$FILESTORE_AUTH" "$@"; }
fs() { $COMPOSE exec -T filestore filestore "$@"; }
# 等到命令成功，最多半分钟。
until_ok() { for _ in $(seq 60); do if "$@" >/dev/null 2>&1; then return 0; fi; sleep 0.5; done; return 1; }
# 在宿主机的挂载命名空间里用 root 挂载、卸载：代替插盘和拔盘。
as_root() { docker run --rm --privileged --user 0 -v "$T:$T:rshared" --entrypoint "$1" filestore "${@:2}"; }
cleanup() {
  $COMPOSE down -t 20 >/dev/null 2>&1 || true
  as_root umount -l "$T/mounts/files" >/dev/null 2>&1 || true
  as_root umount "$T/disks/usb" >/dev/null 2>&1 || true
  # 还挂着东西就不删，免得删到挂载里面的内容。
  if grep -q " $T/" /proc/self/mountinfo; then echo "$T 下还有挂载，没有删" >&2; else rm -rf "$T"; fi
}
trap cleanup EXIT

step "只有网页：没有额外的权限"
$COMPOSE up -d --pull never
until_ok api -f "$URL/api/setup" || fail "服务没有起来"
[ "$(curl -s -o /dev/null -w '%{http_code}' "$URL/")" = 401 ] || fail "没有登录也能打开"
api "$URL/api/setup" | grep -q "\"default_owner\":{\"uid\":$(id -u),\"gid\":$(id -g),\"user\":\"$(id -un)\"" || fail "默认的 uid 不是运行容器的用户"
api -f -X POST -H 'X-Requested-With: filestore' "$URL/api/setup/create?tile_size=1048576" >/dev/null
until_ok api -f "$URL/api/status" || fail "创建之后没有换成正常的服务"
fs location add d1 --driver local-dir -c "path=$T/disks/d1" --enable >/dev/null
fs location online d1 >/dev/null
echo hello | fs file put - /a.txt
[ "$(fs file cat /a.txt)" = hello ] || fail "读回来的不一样"
[ -z "$(find "$T/data" "$T/disks" ! -uid "$(id -u)")" ] || fail "盘上有文件不归运行容器的用户"

step "启动之后才插的盘"
as_root mount -t tmpfs -o "size=64m,uid=$(id -u),gid=$(id -g)" none "$T/disks/usb"
fs location add usb --driver local-dir -c "path=$T/disks/usb" --enable >/dev/null
fs location online usb >/dev/null
[ -e "$T/disks/usb/.location" ] || fail "容器里看到的不是插上的盘"

step "删掉容器再建，换成能挂载的：文件还在"
$COMPOSE down
COMPOSE="$COMPOSE -f compose.mount.yaml"
$COMPOSE up -d --pull never
until_ok api -f "$URL/api/status" || fail "服务没有起来"
[ "$(fs file cat /a.txt)" = hello ] || fail "换了容器之后文件不在了"

step "挂载在宿主机上看得到"
M="$T/mounts/files"
fs mount "$M" --allow-other --auto-mount >/dev/null
[ "$(cat "$M/a.txt")" = hello ] || fail "宿主机上读不到"
other="$(docker run --rm --user 65534:65534 -v "$T:$T:rslave" --entrypoint cat filestore "$M/a.txt")"
[ "$other" = hello ] || fail "加了 --allow-other，别的用户还是读不到"
echo from-host > "$M/b.txt"
[ "$(stat -c %u:%g "$M/b.txt")" = "$(id -u):$(id -g)" ] || fail "宿主机上建的文件归错了人"
[ "$(fs file cat /b.txt)" = from-host ] || fail "宿主机上写的，容器里读不到"

step "强杀之后重新启动，挂载自己恢复"
$COMPOSE kill -s KILL >/dev/null
$COMPOSE start >/dev/null
until_ok grep -q hello "$M/a.txt" || fail "挂载没有恢复"
[ "$(grep -c " $M " /proc/self/mountinfo)" = 1 ] || fail "挂载叠了不止一层"

step "正常停止：挂载不留在宿主机上"
$COMPOSE down
if grep -q " $M " /proc/self/mountinfo; then fail "还挂着"; fi
[ -z "$(ls -A "$M")" ] || fail "挂载点里留下了东西"

echo "全部通过"
