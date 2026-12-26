# 跑系统服务测试的环境：里面真的运行着 systemd，有一个普通用户。
FROM ubuntu:24.04
RUN apt-get update \
  && apt-get install -y --no-install-recommends systemd systemd-sysv dbus dbus-user-session libpam-systemd polkitd fuse3 procps \
  && rm -rf /var/lib/apt/lists/* \
  && useradd -m -u 1100 user
# systemd 只认这个信号是“关机”。
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
