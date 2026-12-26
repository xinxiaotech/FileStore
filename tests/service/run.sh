#!/usr/bin/env bash
# 在一个运行着 systemd 的容器里试系统服务：普通用户登录后启动、开机就启动（真的重启容器）、root 的系统服务。
# 不碰这台机器自己的设置。需要 Docker。
set -euo pipefail
cd "$(dirname "$0")/../.."
IMAGE=filestore-service-test
NAME="filestore-service-test-$$"
BIN="$PWD/target/debug"

step() { echo "== $*"; }
fail() { echo "失败：$*"; docker exec "$NAME" journalctl -n 40 --no-pager || true; exit 1; }
trap 'docker rm -f "$NAME" >/dev/null 2>&1 || true' EXIT

TEST=$(cargo test -p filestore-cli --test service --no-run --message-format=json |
  python3 -c 'import json,sys
for l in sys.stdin:
    m = json.loads(l)
    if m.get("executable") and m["target"]["name"] == "service": print(m["executable"])')
docker build -q -t "$IMAGE" tests/service >/dev/null
# systemd 要管自己的 cgroup；程序放在编译时记下的同一个路径上，测试找得到它。
docker run -d --name "$NAME" --privileged --cgroupns=private --tmpfs /run --tmpfs /tmp \
  -v "$BIN:$BIN:ro" "$IMAGE" >/dev/null

booted() {
  for _ in $(seq 60); do
    s=$(docker exec "$NAME" systemctl is-system-running 2>/dev/null || true)
    case "$s" in running | degraded) return ;; esac
    sleep 1
  done
  fail "容器里的 systemd 没有启动完"
}
# 像用户登录了那样运行。
as_user() {
  docker exec -u user -e XDG_RUNTIME_DIR=/run/user/1100 -e HOME=/home/user -w /home/user "$NAME" "$@"
}
as_root() { docker exec -e HOME=/root "$NAME" "$@"; }
F="$BIN/filestore"
web() { docker exec "$NAME" bash -c 'exec 3<>/dev/tcp/127.0.0.1/8080' 2>/dev/null; }
until_web() { for _ in $(seq 60); do web && return; sleep 0.5; done; fail "$1"; }

# 真的开一个登录会话：用户的 systemd 随它启动。
login() {
  docker exec -d "$NAME" su - user -c 'sleep infinity'
  for _ in $(seq 60); do
    as_user systemctl --user is-active -q default.target 2>/dev/null && return
    sleep 0.5
  done
  fail "没有登录进去"
}

booted
login

step "登记、出错后再启动、停止、卸载，和 linger"
as_user "$TEST" --ignored --test-threads=1 || fail "测试没有通过"

step "手工写的 filestore.service 不动它"
as_user "$F" fs create
as_user bash -c 'mkdir -p ~/.config/systemd/user && echo "[Service]" > ~/.config/systemd/user/filestore.service'
if out=$(as_user "$F" service install 2>&1); then fail "盖掉了手工写的"; fi
grep -q "没有动它" <<<"$out" || fail "$out"
as_user rm .config/systemd/user/filestore.service

step "只在登录后启动的，重启之后不登录就不运行"
as_user "$F" service install
docker restart -t 60 "$NAME" >/dev/null
booted
if web; then fail "没有登录就启动了"; fi
login
until_web "登录后没有启动"

as_user "$F" service uninstall

step "在网页上登记：不影响正在运行的，重启并登录之后自己启动"
docker exec -d -u user -e XDG_RUNTIME_DIR=/run/user/1100 -e HOME=/home/user -w /home/user "$NAME" "$F" serve
until_web "没有启动"
answer=$(docker exec "$NAME" bash -c 'exec 3<>/dev/tcp/127.0.0.1/8080
printf "POST /api/service/register HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nX-Requested-With: filestore\r\nContent-Length: 0\r\n\r\n" >&3
cat <&3')
grep -q '"ok":true' <<<"$answer" || fail "$answer"
web || fail "正在运行的停了"
docker restart -t 60 "$NAME" >/dev/null
booted
if web; then fail "没有登录就启动了"; fi
login
until_web "登录后没有启动"

step "开机就启动的，重启之后不登录也在运行"
as_user bash -c 'printf "[Service]\nExecStart=/bin/sleep infinity\n[Install]\nWantedBy=default.target\n" > ~/.config/systemd/user/other.service'
as_user systemctl --user enable -q other.service
out=$(as_user "$F" service install --boot)
echo "$out"
grep -q "别的受影响的：.*other.service" <<<"$out" || fail "没有说明影响到别的服务"
as_user mkdir files
as_user "$F" mount files --auto-mount
docker restart -t 60 "$NAME" >/dev/null
booted
until_web "开机后没有启动"
for _ in $(seq 40); do as_user mountpoint -q files && break; sleep 0.5; done
as_user mountpoint -q files || fail "没有自动挂载"
as_user "$F" service status
as_user "$F" service uninstall
if web; then fail "卸载之后还在运行"; fi
if as_user mountpoint -q files; then fail "卸载之后还挂着"; fi

step "root：只能登记成系统服务"
as_root "$F" fs create
if as_root "$F" service install 2>/dev/null; then fail "没有要 --boot"; fi
as_root "$F" service install --boot
as_root systemctl is-active -q filestore || fail "没有启动"
docker restart -t 60 "$NAME" >/dev/null
booted
until_web "重启后没有启动"
as_root "$F" service uninstall
if as_root ls /etc/systemd/system/filestore.service 2>/dev/null; then fail "留下了文件"; fi

echo 全部通过
