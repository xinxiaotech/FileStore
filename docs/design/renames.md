# 改过的名字

第一个 release 之前统一过一次名字：旧名 → 新名，和为什么改。旧名不再有效，也没有别名（`list`、`remove` 可以写成 `ls`、`rm`，那是习惯写法，不是旧名）。现在各处用什么名字见 [terms.md](terms.md)。

改的理由有三种：说错了或者有歧义；一件事有两个名字；命令不照同一种规矩。只是看起来更专业的没有改。

## 术语

| 旧 | 新 | 为什么 |
|---|---|---|
| 文件系统级设置（放置策略的） | 默认策略 | 同一个名字还指设置页里的保留空间、检查周期等，会走错页面 |
| 文件系统级的（保留空间、定期检查周期等） | 整个文件系统的设置 | 同上 |
| 预期位置 | 持久副本要求；网页也用这个名字，旁边的说明写“持久副本放几份、放在哪里” | 它是副本要求（几份、放在哪里），不是位置，又和“存储位置”撞字。原来定的网页字段名“持久副本放在哪里”没有用：“用到它的地方”一栏也要写这个名字，两处就成了两个名字 |
| 预期位置放不下的副本 | 别处放不下的副本 | 说的是实际情况：离开这里没有地方放 |
| 重新规划（手动开始的） | 调和，不管谁开始的 | 和自动做的是同一件事；“规划”听起来只是算一遍，其实会复制和删除 |
| 确认有效期 | 核对有效期 | 说的是一次核对的结果多久之内还算数 |
| 恢复保护 | 恢复后保护 | “恢复保护”会读成“把保护恢复起来” |
| 照常修复 | 继续修复 | 和“暂停”成对，也正是 `resume-repair` 的意思 |
| 意外离线后自动恢复 | 离线后自动上线 | 做的就是“上线”；“恢复”已经有另外几种意思 |
| 接入不上、无法核对（说副本时） | 读不到 | 同一个数字两种说法，而用户要知道的是读不到 |
| 未满足 | 未达成 | 同一件事两个词 |
| 数据库自检 | 检查元数据库 | 同一个动作两个名字 |
| 策略预览的“要回收” | 要移除 | 移除的是多余的副本，和迁移预览说法一致；回收是另一步 |
| 网页和程序的提示里的“常驻进程” | 服务 | 同一个程序两个名字；代码注释和设计文档仍叫常驻进程（daemon） |
| 移除存储位置时提示先设为“离线（offline）” | 下线 | 说错了：离线是系统看到的，下线才是用户做的 |
| 另外备份（元数据库的） | 备份 | “另外”相对于快照，单独看不懂 |
| 调和器（网页上） | 调和 | 同一件事两个名字；设计文档说到做调和的那部分程序时仍叫调和器 |
| 沿用、跟随（存储位置的设置） | 和整个文件系统一样 | 说的是同一种选项 |
| 没有成功 | 失败 | 同一种提示两种写法 |

## 命令

规矩：

1. 管理的对象用 `list`、`add`、`show`、`set`、`remove`；`list` 可以写成 `ls`，`remove` 可以写成 `rm`。直接对文件做的才用 `ls`、`rm`、`mv`。
2. `remove` 只去掉记录，`delete` 真的删掉数据。
3. 后果收不回来的，不加 `--yes`（或者 `--confirm 确认码`）就只说明后果；只看不做的都叫 `--dry-run`。
4. 改变存储位置状态的各是一条命令；`set` 只管属性。改回上一层都写 `default`。

| 旧 | 新 |
|---|---|
| `maintain status` | `status` |
| `maintain check` | `check` |
| `maintain tasks` | `task list` |
| `fs name 名称` | `fs set --name 名称` |
| `fs reserve`、`fs check-every`、`fs compression` | `fs set --reserve`、`--check-every`、`--compression`；现在的值看 `fs info` |
| `fs confirm-window` | `fs set --check-valid-for` |
| `metadata snapshot-every`、`metadata snapshot-keep` | `fs set --snapshot-every`、`--snapshot-keep` |
| 上面各条的 `--builtin` | 值写 `default` |
| `fs policy`（不带选项） | `policy show` |
| `fs policy --…` | `policy set --…` |
| `--placement` | `--durable` |
| `--unset expected_placement`、`min_copies` | `--unset durable`、`min-copies`（和选项同名） |
| `fs requirement list、add、set、rm` | `policy requirement list、add、set、remove` |
| `fs binding list、add、set、mv、rm` | `policy binding list、add、set、move、remove` |
| `location set X --desired enabled` | `location enable X` |
| `location set X --desired read-only` | `location read-only X` |
| `location set X --desired offline` | `location offline X` |
| `location set X --desired drained [--no-fallback]` | `location drain X [--no-fallback]` |
| `location set X --inherit-reserve`、`--inherit-check-every` | `location set X --reserve default`、`--check-every default` |
| `location usage X` | `location show X`（另外给出设置和检查要读多少） |
| `location speed-test X` | `location benchmark X` |
| `file speed-test 目录` | `file benchmark 目录` |
| `file put 路径 [--file 本地文件]` | `file put 本地文件 路径`；从标准输入读写 `-` |
| `file rule ls、rm`，`file tag ls、rm`，`file xattr rm` | `list`、`remove`（旧写法仍可用，见规矩 1） |
| `metadata verify` | `metadata check` |
| `metadata snapshot` | `metadata snapshot create` |
| `metadata snapshots` | `metadata snapshot list` |
| `metadata recover --from 目录` | `metadata snapshot restore --from 目录` |
| `metadata recover --from 目录 --list` | `metadata snapshot list --from 目录` |
| `maintain waiting` | `maintain waiting list` |
| `maintain drop-waiting X` | `maintain waiting delete X` |
| `maintain lift-recovery-hold` | `maintain release-recovery-hold` |
| `mounts auto 目录 [--off]` | `mounts auto 目录 on、off` |
| `mount --web 地址` | `mount --listen 地址`（和 `serve` 一致） |
| `blob …` | `debug blob …`（主帮助里不列：它建的 blob 不属于任何文件） |

命令的其他改动：

- `location enable` 也有 `--dry-run`，和 `drain`、`set` 的标签、`remove` 一样先看会引起的改动。原来几样可以写在一条 `location set` 里一起预览，现在各是一条命令，各自预览。
- `location show` 有常驻进程时由它答；驱动的配置里像密钥的值不显示。
- `metadata snapshot list` 不带 `--from` 时列各存储位置上的，带的时候列那些目录里的，不用元数据库。
- `fs set`、`policy set` 至少要一个选项；看现在的值用 `fs info`、`policy show`。
- 命令行和网页显示期望状态时用中文，排空按实际写“排空中”或“已排空”。
- 列表里每条命令只有一句话，细节在它自己的 `--help` 里。

查过、不改的：

- `key status|backup|confirm|import|change`、`location encrypt X on|off|renew`、`maintain rewrite`、`maintain reclaim --now [--yes]`：已经合上面的规矩。
- `maintain waiting delete` 用 `--confirm 确认码` 而不是 `--yes`：看过之后那一批可能变了，确认码认得出是不是看过的那些。`maintain reclaim --now --yes` 的 `--until` 是同一个用处。
- `mounts`（不带子命令就是列出）、`mount`、`umount`：照系统里同名命令的习惯。

## 代码、数据库和接口

元数据库的结构版本从 28 改成 29。

| 旧 | 新 | 在哪里 |
|---|---|---|
| `expected_placement` | `durable_requirement` | 列、接口字段、代码 |
| 请求字段 `placement` | `durable` | `/api/policy/change` |
| `fs_level`、表 `fs_level_settings`、改动 `set_fs_level` | `default_policy`、表 `default_policy`、`set_default_policy` | 表、接口、代码 |
| 表 `gc_queue`、`gc_grace` | `reclaim_queue`、`reclaim_grace` | 表、代码；动作一直叫 reclaim |
| `confirm_window`、`/api/fs/confirm-window` | `check_valid_for`、`/api/fs/check-valid-for` | 参数键、接口、代码 |
| `speed_test`、`speed-test`、模块 `speed` | `benchmark` | 参数键、任务种类、接口、代码；speed test 更常指测网速 |
| 检查结果的 `repaired` | `quarantined_count` | 上次检查的记录、接口、代码；它数的是隔离了几份，不是修复了几份 |
| `uniqueBytes`、`uniqueFileCount` | `onlyCopyBytes`、`onlyCopyFileCount` | 网页前端；接口一直是 `only_copy_bytes` |
| `drop_waiting`、任务种类 `drop-waiting`、`/api/waiting/drop` | `delete_waiting`、`delete-waiting`、`/api/waiting/delete` | 接口、任务记录、代码；和命令一致 |
| `/api/recovery-hold/lift` | `/api/recovery-hold/release` | 接口、代码 |
| `/api/metadata/verify` | `/api/metadata/check` | 接口、代码；verify 只指核对副本 |
| `docs/design/speed-test.md`、`benchmarks.md` | `benchmark.md`、`measurements.md` | 前者是“测速”的设计，后者是测量记录 |
| 文件系统的所有者（界面、文档）；`owner_uid`、`owner_gid`（`/api/status`） | 根目录的 uid:gid；`root_owner` | 就是根目录的属主、属组，另起一个名字像是别的东西 |

## 考虑过、没有改的

| 名字 | 为什么留着 |
|---|---|
| object、tile（网页上也是） | 就是实际的东西，换成“数据块”隔一层；第一次出现处解释一次 |
| 调和、整理、回收 | 准确；第一次出现处解释一次 |
| 期望状态、观察状态 | 准确，和代码的 desired、observed 对得上 |
| 点名（存储位置）、算数的副本、暂缓修复的副本 | 没有说错，也只有这一个名字；换掉只是显得正式。“有效副本”还会和缓存副本的“有效期”混 |
| 期望状态的值 `drained` | 它是目标，和 `enabled`、`offline` 同类；给人看的地方按实际写“排空中”或“已排空” |
| 代码里的 `global`（整个文件系统的设置） | `fs_level` 去掉之后只剩这一个名字 |
