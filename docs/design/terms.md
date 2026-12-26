# 术语表

一个东西在同一处只用一个名字；文档、代码、命令行和网页各用什么名字，对照写在表里。

- **中文**：设计文档、命令行的说明和输出、网页都用它。网页给普通用户看，有几个词换了说法，写在“命令和网页”一栏。
- **代码名**：用在代码、接口和数据库里。
- **命令和网页**：对应的命令或参数；网页的说法和“中文”一栏不同时写出来。空着的是没有命令、网页的说法也一样。

各设计文档仍自己定义用到的术语，这里只做对照。改过的名字见 [renames.md](renames.md)。

代码名的规则：

- 大小写按各处的惯例，单词一一对应：
  - Rust：类型用大驼峰（`ReplicaRequirement`），字段、变量、函数用小写加下划线（`min_copies`）。
  - 数据库的表和列、网页接口 JSON 的字段：小写加下划线（`replica_count`）。
  - TypeScript：类型用大驼峰，字段和变量用小驼峰（`replicaCount`）。界面和接口之间在接口调用那一层转换。
- **单数**：某种东西的名字，以及专门存放这种东西的地方——类型、数据库的表、存储位置里的目录。和代码名只差大小写和下划线（类型 `Replica`、表 `replica`、目录 `object/`）。
- **复数**：装着多个元素的值——数组字段、列表变量（`replicas: Vec<Replica>`）。
- **数量和字节数**：写成 `名词_count`、`名词_bytes`，名词用单数（`replica_count`、`only_copy_bytes`），不用复数表示数量。

表里没有列出的派生名字按这些规则从代码名推出来。

## 基本

| 中文 | 代码名 | 命令和网页 | 说明 |
|---|---|---|---|
| 存储位置 | `Location` | | 一块盘、一个分区、一个网盘或一个对象存储桶 |
| blob | `Blob` | | 可变字节串，普通文件的内容 |
| 文件系统名称 | 字段 `name`（文件系统信息里） | | 给文件系统起的名字，只用来显示；创建时起，之后可以改 |
| tile | 字段、参数 `tile_size`，序号 `tile_idx` | | blob 偏移空间里定长、对齐的一格；tile 大小创建文件系统时定下，之后不能改 |
| object | `Object` | | blob 数据的不可变片段，复制和迁移的单位 |
| slice | 表 `slice` | | blob 的一段内容指向某个 object 的某一段；后写的盖住先写的 |
| 刷出 | flush | | 把内存里还没写下的内容写成 object、放到存储位置上，记进元数据库 |
| 编码 | codec，`Codec`，列 `object.codec`，取值 `none`、`zstd` | | 一个 object 存下的字节是原样还是压缩过的 |
| 压不动的（object） | 列 `object.incompressible` | | 试过压缩、省不下多少的 object，手动整理不再为压缩读它 |
| 解不开（的 object） | undecodable，列 `object.undecodable`（原因），模块 `data/undecodable`，字段 `undecodable_object_count`，文件状态的值 `undecodable` | | 存下的字节和校验和对得上，却解不出内容；每份副本都一样，不算损坏、不隔离 |
| 存下的大小 | `stored_size`，合计写作 `stored_bytes` | | object（或文件的数据）压缩之后的字节数，一份副本占的空间；`size` 是压缩之前的 |
| 副本 | `Replica` | | 某个 object 在某个存储位置上的一份拷贝 |
| 校验和（object 的） | `Checksum`，列 `object.checksum` | | 存下的字节（压缩之后、加密之前）的 BLAKE3，32 字节；各份副本共用一个 |
| 核对 | verify，字段 `verified_at` | | 把一份副本整份读出，核对大小和校验和；结果是无误、有问题，或读不到（所在的存储位置离线或没有接入） |
| 完整性检查 | check | `check`；网页“检查” | 逐个核对一批副本（一个文件或全部）的任务，发现可修复的副本时自动修复 |
| 隔离 | 副本状态 `quarantined`，字段 `quarantined_at`、`quarantined_count` | `maintain quarantine list`、`maintain quarantine delete` | 修复时给损坏或丢失的副本的状态：不再算数、读取不用，记录和文件留着，用户确认后删除。检查结果里的 `quarantined_count` 是那次隔离的份数 |
| 隔离原因 | 字段 `quarantine_reason`、`reason`，取值 `corrupt`、`missing` | | 副本为什么被隔离：文件在但内容对不上（损坏），或文件不在（丢失） |
| 补齐 | refill，字段 `refill`，取值 `done`、`waiting`、`blocked`；被隔离的副本合计里的字段 `blocked_count` 是取值为 `blocked` 的份数 | | 一份被隔离的副本所属的 object 有没有重新达到要求。界面和命令行的说法：`done` 已在别处补齐；`waiting` 等待补齐（调和器会补，或者在等能写的存储位置）；`blocked` 删除后才能补（缺的那份只能放在这份被隔离的副本所在的存储位置上） |
| 恢复（被隔离的副本） | restore，字段 `restored` | | 被隔离的副本又通过核对，重新成为算数的副本 |
| 暂停自动修复 | `RepairPause`，字段 `repair_paused`、`paused` | | 一个存储位置一次出现大量丢失时，不再隔离它上面有问题的副本，等用户处理 |
| 暂缓修复的副本 | held replica，表 `repair_held`，字段 `held` | | 所在的存储位置暂停了自动修复、因而没有隔离的有问题的副本（丢失的或损坏的） |
| 定期检查 | periodic check，任务 `periodic-check` | | 常驻进程按轮自己做的检查：每轮只核对最后核对时间早于周期的副本 |
| 定期检查周期 | `CheckEvery`，字段和列 `check_every`（接口里是毫秒数，0 是不定期检查；元数据库里是文字：毫秒数，或者 `off`），模块 `periodic` | `fs set --check-every`、`location set --check-every` | 副本最后核对之后多久到期、要被定期检查再读一遍；可以是“不定期检查” |
| 上一轮定期检查 | `last_periodic_check`（`param` 表的键，接口里是 `/api/periodic-check` 的 `last`） | | 最近做完的一轮定期检查的结果，写法同上次检查（整体检查的结果）；不算上次检查 |
| 读到损坏之后的核对 | recheck，任务 `recheck` | | 读取时读到损坏的副本之后，常驻进程核对那些 object 的每份副本、按检查的规则修复 |
| 继续修复 | resume repair，任务 `resume-repair` | `maintain resume-repair` | 用户确认之后，把一个暂停了自动修复的存储位置上暂缓修复的副本按修复的规则处理，并解除暂停 |
| 确认丢失的副本 | confirmed，`repair_held` 里 reason 为 `confirmed` 的行 | | 继续修复时没能隔离（找不到另一份好副本）的暂缓修复的副本：不再暂缓，也不计入大量丢失的判定 |
| 算数的副本 | counted replica，字段里写作 `counted` | | 没有被隔离的副本：满足条目、算进保底份数、可以读的只有它们 |
| 持久副本 | durable replica | | 满足持久副本要求里某个条目的副本 |
| 副本不足（的 object） | short，字段 `short_object_count`、`short_bytes`；其中按配置也凑不满的 unfillable，字段 `unfillable_object_count` | | 按它所属文件的策略，持久副本要求里有条目还缺副本 |
| 缓存副本 | cached replica | | 不满足任何条目的副本，带有效期 |
| 受保护的缓存副本 | protected cached replica，字段里写作 `protected`、`protected_cache` | | 去掉它剩下的副本就少于保底份数（或一份都不剩）的缓存副本：过了有效期也不淘汰 |
| 内存缓存 | memory cache，`MemoryCache`，参数 `memory_cache_bytes` | | 常驻进程（或一次命令）内存里留着的、最近读过的 object 的内容；和读缓存、缓存副本不是一回事，那些是存储位置上的副本 |
| 别处放不下的副本 | unplaced replica，字段 `unplaced_count`、`unplaced_bytes`，界面 `drainUnplaced` | | 排空中的存储位置上的持久副本，它的 object 按现在的存储位置规划，持久副本要求凑不满（符合条件的存储位置不够、分散不开、离线或写满）：它留在那里，挡着排空完成 |
| 存储位置管理 | 模块 `locations` | | 保存存储位置的记录、执行生命周期操作的控制面组件 |
| 常驻进程 | daemon（`serve`、`mount` 运行着的那个） | 命令行的输出写“运行中的服务（serve 或 mount）”；网页写“服务” | 独占元数据库、做后台任务、提供网页和挂载的进程；同一个文件系统同时只有一个 |
| 存储位置视图 | 接口 `Locations`，元素 `LocationInfo` | | 数据层读到的各存储位置的名称、标签、期望状态和观察状态 |
| 存储位置标签 | 字段、列 `tags`（记录 `LocationRecord`、视图 `LocationInfo` 里） | `location set --tag` | 打在存储位置上的 `键=值`，用来挑存储位置 |
| 文件标签 | 表 `file_tag`，来源 `TagSource` | `file tag` | 打在 inode 上的 `键=值`，用来挑文件；带来源 |
| 标签 | `Tags`（键到值的映射） | | 两种标签共同的写法 `键=值`；只说通用概念时用 |

## 存储位置的状态与后台任务

| 中文 | 代码名 | 命令和网页 | 说明 |
|---|---|---|---|
| 驱动 | `Driver` | `driver list` | 一种存储实现的类型，例如本地目录、网盘 |
| 外部驱动 | external driver，类型 `ExternalDriver`，模块 `storage::external` | | 用户自己装的驱动：一个程序加一份说明文件，一个存储位置一个进程 |
| 驱动目录 | driver directory，本机配置目录里的 `drivers/` | | 放外部驱动的地方，每个驱动一个子目录，目录名是驱动的 id |
| 说明文件 | manifest，类型 `Manifest`，文件 `driver.json` | | 外部驱动对自己的描述：id、名称、版本、怎么启动、有哪些配置项 |
| 配置项 | setting，类型 `Setting`，字段 `settings` | | 驱动要用户填的一项，添加存储位置的表单按它生成 |
| 启用（驱动） | enable，状态 `enabled` | `driver enable`、`driver disable` | 用户同意在这台机器上运行这个外部驱动，记在本机配置里；和存储位置的期望状态“启用”是两回事 |
| 指纹（驱动） | fingerprint | | 驱动目录里全部文件一起算出的 SHA-256，启用时记下，每次启动前核对 |
| 租约文件（rclone 驱动） | lease，文件 `.lease` | | 存储位置里的一个小文件，记着哪个程序正在用它、到什么时候；和待删除表的租约是两回事 |
| 段文件驱动 | segment file driver，驱动名 `local-segments` | 界面上写“本地目录（段文件，试验性）”，另一种写“本地目录（每个 object 一个文件）” | 把 object 全部接着写进少数几个大文件的本地驱动；和一个 object 一个文件的本地目录驱动并存 |
| 段文件 | segment，目录 `segment/`，扩展名 `.seg` | 界面上也叫段文件，第一次出现时解释一次 | 段文件驱动放 object 的文件 |
| 段文件的状态 | `SegmentState`，接口 `/api/location/segments` | 段文件页 | 正在写 `writing`、写完了 `done`、等待合并 `due`、正在合并 `merging`、等着删掉 `deleting`、暂不合并 `held_back`、有坏的地方 `damaged`、整个读不懂 `unreadable` |
| 合并（段文件） | merge，任务种类 `merge`，模块 `data/merge`，接口 `/api/location/merge` | `maintain merge`，按钮“现在就合并” | 把几个段文件里还在用的 object 抄进新的，删掉旧的，腾出空间；和“整理”（重写零碎的 slice）是两回事 |
| 删除记录 | delete record，`Kind::Delete` | | 段文件里没有内容的一条，说明哪个段文件里的哪一条 object 记录删掉了 |
| 目录记录 | directory record，`Kind::Directory`，类型 `Directory` | | 段文件末尾的一条，列出里面全部的 object 和删除记录 |
| 记录号 | record number，`seq` | | 段文件里每条 object 记录一个的 64 位数，每次接入从随机数开始，合并时不变；删除记录靠它认准一条 |
| 结尾 | end record，`Kind::End`，类型 `End` | | 段文件最后的 64 字节，指出最近的目录记录在哪里、是不是正常停下的 |
| 合并一步 | `merge_step`，`MergeStep`、`MergeUrgency` | | 段文件驱动合并的单位：上层给出最多抄多少、有多急，返回做了多少、还剩多少 |
| 合并的情形 | `MergeCase`，`MergeState::text`，接口里 `merge.case`、`merge.text`（加密的接口里 `old_content.merge`） | 见界面 | 删掉了、还占着的现在为什么不腾、什么时候腾；命令行、网页、错误里是同一句 |
| 删掉了、还占着 | `reclaimable`（`Stat` 的字段，接口同名） | | object 已经删掉、它在段文件里占的地方还没有腾出来 |
| 旧内容（段文件里） | `old_content`，类型 `OldContent` | | 启用加密或怀疑泄露之后，删掉了、还留在段文件里的没有加密的（或者用可能泄露了的密钥加密的）内容；合并掉才没有 |
| 有没有留着删掉了的内容 | `Residue`，`residue` | | 驱动明说盘上还有没有删掉了的内容：一点也没有、没有删掉了的、可能有。只凭它去掉“旧内容”的记号 |
| 合并要用的（保留空间的一层） | `ReserveLayer::Merge`，`keep_free` | | 设置的保留空间比合并抄一份要的少时，按要的算 |
| 身份标记 | `identity` | | 写在存储位置里的存储位置 ID，接入和上线时核对，防止接错 |
| 期望状态 | `DesiredState`，字段 `desired` | `location enable`、`read-only`、`offline`、`drain` | 用户想让存储位置处于什么状态：待启用、启用、只读、下线、排空。名字描述目标，不描述是否已经完成 |
| 观察状态 | `ObservedState`，字段 `observed` |  | 系统看到存储位置实际怎样：在线、正在确认、离线、需要处理、降级、设备只读 |
| 待启用 | 期望状态的值 `Pending`（`pending`） | | 存储位置添加之后、启用之前：什么都不用它，条目匹配时不算它；只能启用或移除 |
| 迁移预览 | location preview，模块 `location_preview`，`LocationPreview`、`LocationChange` | | 启用、改标签、排空、强制移除一个存储位置之前，说出会引起的复制和移除、搬不走的和原因、会丢失的数据；不改变任何东西 |
| 会读不到的数据的摘要 | `LossDigest`，接口 `confirm` | | 强制移除的预览给出、确认移除时带回的一个值，认得出会读不到的是哪些 object、各怎么了 |
| 上线 | online | `location online` | 把离线或下线的存储位置重新接入，核对身份标记：由用户触发，或者离线后自动上线 |
| 下线 | 期望状态的值 `Offline`（`offline`） | `location offline` | 用户让存储位置停用，可以拔下来。和“离线”不同：离线是系统看到它访问不到 |
| 离线 | 观察状态的值 `Offline` | | 系统看到存储位置访问不到（拔掉了、断网了、路径不在），不是用户要求的 |
| 只读 | 期望状态的值 `ReadOnly`（`read-only`） | `location read-only` | 用户让存储位置不再接收新数据，已有的照常读 |
| 接入 | attach，模块 `locations`，`attach_all` | | 按记录打开一个存储位置、核对身份标记，之后才能读写它 |
| 回到的期望状态 | 列 `resume_desired`，界面 `resumeDesired` | | 下线或排空之前的期望状态（启用或只读）：上线、取消排空时回到它 |
| 正在确认 | `confirming` | | 接连访问不到之后，读身份标记确认存储位置是不是离线了的那几秒：不读写它，之后回到在线或者判定离线 |
| 又能访问了 | `reachable` | | 离线（判定离线，或者没有接入成功）的存储位置，后台探测读到了它自己的身份标记：仍然离线，等着自动上线或者用户上线 |
| 离线后自动上线 | `auto_online`（记录、接口），界面 `autoOnline` | `location set --auto-online` | 每个存储位置一个开关，默认打开：不是用户下线的，又能访问、确认还是它自己之后自动上线 |
| 排空 | 期望状态的值 `Drained`（`drained`） | `location drain`；做的过程中显示“排空中”，做完显示“已排空” | 目标是存储位置上不再有副本：把副本放到别处，完成后才能移除 |
| 取消排空 | `cancel_drain` | `location cancel-drain` | 排空中的存储位置回到排空之前的期望状态（启用或只读）；已经搬走的数据不再搬回 |
| 唯一副本 | only copy，字段 `only_copy_bytes`、`only_copy_count` | | 某个 object 只在这一个存储位置上有的副本 |
| 清点 | `Survey`，`DataLayer::survey` | | 看一遍全部副本，数出各存储位置和整个文件系统的份数、大小；`counted_at` 是从什么时候开始数的 |
| 调和 | reconcile，任务种类 `reconcile` | `maintain reconcile`；网页第一次出现处解释一次 | 按策略补缺的副本、移除多余的副本；后台自己做，用户也可以手动开始，是同一件事（谁开始的看发起方） |
| 全量调和的请求 | `param` 里的键 `reconcile_requested`，`request_full_reconcile` | | 绑定、副本要求、默认策略改了之后记下的“尽快对所有 object 调和一次”，做完才清掉 |
| 整理 | compact | `maintain compact` | 把 tile 里零碎、被遮住的 slice 重写成新 object |
| 回收 | reclaim，待删除表 `reclaim_queue` | `maintain reclaim` | 物理删除到期的待删除记录对应的文件 |
| 淘汰 | evict | | 去掉到期的缓存副本的记录（所在的存储位置触到保留空间时没到期的也去掉），文件交给回收 |
| 旧数据删不掉 | `DeleteProblem`，`DeleteProblem::text`，字段 `pending_delete.problem`（`text`、`why`、`since`） | 界面“有的删不掉” | 一个存储位置上接连删不成的：驱动说的原因、从什么时候起、可以做什么；命令行、网页、不能移除的原因里是同一句 |
| 等待删除的旧数据 | `PendingDeletes`，字段 `pending_delete`（`count`、`bytes`、`unsized_count`、`first_due_at`、`last_due_at`、`problem`） | 网页“旧数据等待删除” | 待删除表里要删的文件（不含进行中的写入和复制的登记），过了宽限期由回收删掉 |
| 孤儿 | orphan | | 不属于任何文件的 blob、没有被引用的 object；放它们的检查还没有设计 |
| 现在就删 | `end_grace_now`，接口 `/api/reclaim/now` | `maintain reclaim --now` | 不等宽限期，把等着删除的都算到期，接着回收一次 |
| 删副本前的核对 | 模块 `data/confirm` | | 还在用的 object 的一份副本被删之前，把剩下的副本读出来核对，确认完好的够保底份数才删 |
| 核对有效期 | `check_valid_for`（`param` 表的键，毫秒数；接口里同名），模块 `check_valid_for` | `fs set --check-valid-for`；网页同名，说明写“核对过的副本，多久之内不用再读一遍” | 一次核对的结果多久之内还算数：这么久之内核对过的副本，删别的副本之前不再重读；0 是每次都重读 |
| 等待确认（的副本） | waiting，`Waits`，`WaitingAt`，模块 `data/waits` | `maintain waiting list` | 该删、但剩下的副本现在确认不了的副本，按在等哪个离线的存储位置上线汇总 |
| 其他副本读不出来（因而先留着的） | `Unconfirmed`，模块 `data/unreadable`，接口 `unread` | | 该删、但靠来确认的副本丢失、损坏或读出错，因而没有删的 object；不是在等哪个存储位置上线 |
| 不等了，直接删 | `delete_waiting`，任务种类 `delete-waiting` | `maintain waiting delete` | 用户让一批等待确认的副本不等那个存储位置上线就删：那里的副本不经核对就算数 |
| 这一批的摘要 | `Digest`，接口 `confirm` | | 等待确认的副本给用户看时带的一个值，确认“不等了”时带回，认得出还是不是那一批 |
| 后台任务 | `Task`，种类 `Kind`，登记处 `Tasks`（模块 `tasks`） | `task list` | 常驻进程在后台执行的维护（调和、回收、淘汰缓存、完整性检查、定期检查、继续修复、读到损坏之后的核对、整理、合并、重写副本、对已有文件应用规则、不等了直接删、快照、测速）；看得到进度，可以取消、暂停。同一组的同时只有一个：每种自成一组，只有检查、定期检查、继续修复和读到损坏之后的核对算一组 |
| 排队、排着 | `Queued`，`Tasks::submit`，字段 `queued`、`queued_at` | | 手动开始的后台任务在同组的任务进行时等在后面；和排着的一模一样的那次合并 |
| 被中断 | interrupted，字段 `interrupted`，任务记录的结果 `interrupted` | | 常驻进程停止（或没有正常停止）时进行中或排着的后台任务的结局；不自动重做 |
| 暂停（后台任务） | paused，字段 `paused`（`pause_reached`：已经停住），`Tasks::pause`、`pause_all` | | 让一个进行中的后台任务在两份之间停住，直到继续或取消；不保存。和“暂停自动修复”是两回事 |
| 限速 | limit，字段 `limit`、`bytes_per_sec`，设置 `task_limit.<种类>`（`param` 表） | | 一种后台任务每秒最多读写的字节数；不限是没有这项（接口里 0） |
| 任务记录 | task record，表 `task_record` | | 记在元数据库里的后台任务：开始时记下，结束时补上结果，只留最近结束的 500 条 |
| 后台事件 | event，表 `event` | | 常驻进程记下的一句话的事件（后台任务的结果、出错等），只留最近的 500 条 |
| 发起方 | `Origin`，字段 `origin`：`manual`（手动开始）、`auto`（常驻进程自己发起） | | 后台任务是谁开始的 |
| 元数据库备份 | backup | `metadata backup`、`metadata restore` | 用户手动把元数据库拷到自己选的路径上的一个文件，系统不清理，用 `metadata restore` 恢复；和放在存储位置里、定期做、自动清理的元数据库快照不是一回事 |
| 元数据库快照 | snapshot，任务 `snapshot`，模块 `snapshot` | `metadata snapshot create`、`metadata snapshot list` | 元数据库在某一时刻的完整、一致的拷贝，放在存储位置的快照区里，用来在元数据库丢失时恢复；常驻进程按间隔定期做，也可以手动做 |
| 快照区 | snapshot area，驱动方法 `put_snapshot`、`get_snapshot`、`list_snapshots`、`delete_snapshot`；本地目录驱动的目录 `metadata/` | | 存储位置里和 object 分开、按名字存取整个文件的地方，只放元数据库快照 |
| 文件系统 id | `fs_id`（`param` 表的键） | | 创建文件系统时生成的随机 id，快照的名字带着它，用来认出快照属于哪个文件系统 |
| 快照间隔 | `snapshot_every`（`param` 表的键；元数据库里是毫秒数或 `off`，接口里是毫秒数，0 是不定期做） | `fs set --snapshot-every` | 常驻进程多久做一次元数据库快照 |
| 主密钥 | master key，`MasterKey`，表 `master_key` | `key …` | 每个文件系统一把，锁住数据密钥，自己不加密数据；备份它就是把它显示出来抄下或存成文件，不另起名字 |
| 数据密钥 | data key，`DataKey`，表 `data_key`；副本用的是哪把记在 `replica.key_id`，存储位置现在写入用的记在 `location.key_id`，全 0 是没有加密 | | 真正加密副本的密钥，每个加密的存储位置一把当前的，用主密钥锁好存放；界面上不出现 |
| 退役（密钥） | retired：不是当前的主密钥，也不是哪个存储位置写入用的 | | 换过、停用之后的密钥：只用来打开以前的，不再加密、锁住任何新的东西，也不销毁；怀疑泄露时已经有的另外标出（`leaked`）。界面上不出现，只说“旧主密钥” |
| 放弃（主密钥） | given up：`master_key` 里锁着它的是它自己；重新开始是 `start_over` | | 主密钥和备份都找不回来，用户决定换新的重新开始：不再为它等着，锁着的都留着，以后找到了导入就能读。界面上说“找不回来了，重新开始” |
| 快照密钥 | snapshot key | | 每份加密的元数据库快照自己的密钥，用主密钥锁好写在它的开头；界面上不出现 |
| 密钥文件 | key file，`KeyFile` | | 加密的存储位置的快照区里放锁好的密钥的文件；界面上不出现，只有打不开它、接入不了时说出是哪个文件 |
| 重写副本 | rewrite，任务种类 `rewrite` | `maintain rewrite` | 启用、停用加密或换数据密钥之后，把一个存储位置上已有的副本一份份换成现在的方式的后台任务 |
| 快照保留份数 | `snapshot_keep`（`param` 表的键） | `fs set --snapshot-keep` | 每个存储位置上同一个文件系统的快照留最新的几份 |
| 找回（副本） | refound，`CheckReport::refound`，模块 `data/refind` | | 副本表说在的地方没有好副本时，在别的存储位置上按 id 找到、核对通过、记成副本 |
| 还没有查过 | unchecked，`Unchecked`，`unchecked.<存储位置 id>`（`param` 表的键） | | 元数据库和这个存储位置可能不是同一个时候的（恢复过元数据库，或者盘换成了以前的拷贝），整体检查还没有读过它的全部副本；在那之前不删、不重写它上面的副本 |
| 恢复后保护 | recovery hold，`RecoveryHold`，`recovery_hold`（`param` 表的键），解除是 release | `maintain release-recovery-hold` | 元数据库从快照或备份恢复之后，整体检查查过全部存储位置之前，不删除任何 object 文件、不移除任何副本 |
| 从快照恢复 | recover | `metadata snapshot restore` | 元数据库丢失时，从用户指出的存储位置里找到这个文件系统最新的好快照，写成新的元数据库 |
| 宽限期 | `reclaim_grace` | | 撤销的数据在物理删除前多留的时间，保护还在读它的读者 |
| 租约 | `lease` | | 进行中的写入和复制登记的保护时长，由操作自己续期 |
| 加速模式 | boost | | 临时放松持久性换取写入速度的几档 |
| 测速 | benchmark，任务种类 `benchmark`，模块 `benchmark` | `location benchmark`、`file benchmark` | 用户开始的一次测量，量大文件和小文件的读写有多快，临时数据测完删掉 |
| 存储位置测速 | 结果 `BenchmarkResult`（`param` 表的键 `benchmark.<存储位置 id>`） | `location benchmark` | 直接在一个存储位置上测，是后台任务 |
| 上次测速 | `benchmark.last`（接口） | `location benchmark --last` | 一个存储位置最近一次有结果的测速，只留一次 |
| 目录测速 | `param` 表的键 `benchmark_dir`（没删掉的临时子目录） | `file benchmark` | 经过整个文件系统在一个目录里测，和存储位置测速对比 |

## 放置策略

| 中文 | 代码名 | 命令和网页 | 说明 |
|---|---|---|---|
| 放置策略（简称策略） | `Policy` | | 持久副本要求 + 保底份数 + 读策略 + 写策略，是一个值 |
| 选择器 | `Selector` | | 按存储位置标签或点名筛选存储位置 |
| 点名（存储位置） | `Selector::Named`，字段 `named`（接口里每项带 `id`、现在的名字 `name`、`removed`） | | 选择器的一种写法：直接列出若干个存储位置，记的是存储位置 ID，改名后仍然指向它 |
| 已移除的存储位置 | `removed` | | 选择器点名、之后被强制移除的存储位置：不匹配任何存储位置；用到它的条目按剩下的算达没达成，另外提示用户改掉 |
| 副本要求条目（简称条目） | `ReplicaRequirementClause` | | `n of 选择器`，可带分散条件 |
| 未达成 | unsatisfied，字段 `unsatisfied` | | 条目要的份数现在凑不满 |
| 分散键 | `spread_by` | | 条目的分散条件用的存储位置标签的键：取值相同的存储位置至多选一个 |
| 副本要求 | `ReplicaRequirement` | | 一组条目，可以起名字，被持久副本要求和缓存要求引用 |
| 起了名字的副本要求 | `NamedRequirement`，表 `replica_requirement`（条目在 `replica_requirement_clause`） | `policy requirement` | 存下来、被绑定和默认策略按编号引用的副本要求 |
| 持久副本要求 | `durable_requirement` | `--durable`；网页的说明写“持久副本放几份、放在哪里” | 策略里说持久副本放几份、放在哪里的那个副本要求 |
| 保底份数 | `MinCopies`，字段 `min_copies` | `--min-copies` | 任何时候至少保有几份互相独立的副本，写入时达到才回报 |
| 计数键 | `count_by` | `--count-by` | 保底份数按哪个存储位置标签的键去重计数 |
| 保留空间 | `Reserve`，列 `location.reserve`（存储位置自己的设置），`param` 里的键 `reserve`（整个文件系统的设置）；字段 `reserve`（生效的字节数）、`reserve_setting`（存储位置自己的设置）、`reserve_from`（生效值来自哪一层：`location`、`global`、`builtin`）、`reserve_share_unknown`（有比例而总空间不知道） | `fs set --reserve`、`location set --reserve` | 存储位置的可用空间不高于它时不再往那里放新数据；绝对值、占总空间的比例或两者（取较大者） |
| 这里存了、其他占用、还剩 | 字段 `replica_bytes`、（算出来的）、`free`；`same_disk`（同一块盘上的别的存储位置） | | 一个存储位置所在的盘的空间分成的三段：FileStore 在这里的副本、盘上别的东西（包括等着删除的旧数据、被隔离的副本、FileStore 自己的其他文件）、剩余空间 |
| 触到保留空间 | `reserve_hit` | | 存储位置设了保留空间，可用空间已经不高于它 |
| 备用存储位置 | `fallback_locations`（一个 `Selector`） | `policy set --fallback`、`--fallback-at` | 持久副本要求和写缓存凑不够保底份数时，临时放副本的存储位置；整个文件系统一份，默认为空 |
| 排空时用备用存储位置 | 列 `location.drain_fallback`，字段 `drain_fallback`；接口参数 `no_fallback` 表示不用 | `location drain --no-fallback` 表示不用 | 这次排空可不可以把保底份数需要、别处放不下的副本放到备用存储位置；只在排空期间记着，默认可以 |
| 备用副本 | fallback replica，列 `replica.fallback`，字段 `fallback`、`fallback_replica_count`、`fallback_replica_bytes`、`fallback_object_count` | | 因为凑不够保底份数而放在备用存储位置上的缓存副本，副本记录上带标记 |
| 缓存要求 | `CacheRequirement` | | 一个副本要求加有效期 |
| 有效期 | `ttl` | | 缓存副本留多久 |
| 读策略 | `Policy.read_cache`，设置里的一部分是 `ReadPart` | | 读缓存：一个缓存要求，或不建缓存 |
| 写策略 | `WritePolicy`，字段 `write`，设置里的一部分是 `WritePart` | | 同时写几份持久副本，和写缓存：一个缓存要求，或不用 |
| 同时写几份持久副本 | `concurrent_copies` | `--concurrent-copies` | 写入时同时直接写的持久副本份数；配了写缓存时可以是 0 |
| 读缓存、写缓存 | `Policy.read_cache`、`WritePolicy.cache` | `--read-cache`、`--write-cache` | 读策略、写策略里的缓存要求 |
| 存储形态 | 网页前端的 `form`；后端还没有 | | object 多大 |
| 压缩（总开关） | `compression`（`param` 表的键，`on` 或 `off`；没有就是内置默认，开），模块 `compression`；接口 `/api/fs/compression` | `fs set --compression` | 以后写入的 object 要不要先试着压缩；整个文件系统的设置 |
| 份数里的“全部” | `all` | | 条目里是符合条件的每个存储位置；同时写几份持久副本里是持久副本要求能达到的上限。保底份数没有“全部” |

## 文件标签与放置规则

| 中文 | 代码名 | 命令和网页 | 说明 |
|---|---|---|---|
| 绑定 | `Binding` | `policy binding` | 文件标签条件，加上策略里的任意几部分 |
| 默认策略 | `PolicyConfig.default_policy`（类型 `PolicyParts`），表 `default_policy`，接口字段 `default_policy`，网页前端的 `DefaultPolicy` | `policy show`、`policy set` | 没有绑定给出某一部分时用的值 |
| 整个文件系统的设置 | 来源写作 `global`（`reserve_from`、`check_every_from`），代码里是 `reserve::global`、`periodic::global`；其余的各是 `param` 表的一个键 | `fs set`；存储位置那边的选项写“和整个文件系统一样” | 名称、保留空间、定期检查周期、压缩、核对有效期、快照的间隔和份数；存储位置自己没有设置时用它 |
| 内置默认 | builtin | 参数值写 `default` | 默认策略（或整个文件系统的设置）也没有给出时的固定值 |
| 新文件规则 | `NewFileRule`，表 `file_rule`；其中的一条是 `RuleLine`（表 `file_rule_line`） | `file rule` | 设在目录上，新建的普通文件自动得到哪些文件标签 |
| 扩展名条件 | 字段 `extensions` | | 新文件规则里一条规则的条件：文件名最后一个点之后的部分，不分大小写；空表示任何普通文件 |
| 失效的规则 | orphaned rule，字段 `orphaned_at`、`last_path`；文件标签的 `rule_state` 值 `orphaned`（界面 `ruleOrphaned`） | | 目录已删除的新文件规则 |
| 类别 | 字段 `by_rule`（规则打的为真）、`rule_id`；代码里是 `TagSource.rule`（`RuleTag`） | | 文件标签是新文件规则打的（规则），还是别的途径写的（非规则） |
| 规则已删除 | `RuleTag::Deleted`，接口字段 `rule_state` 的值 `deleted`（界面 `ruleDeleted`） | | 打这个标签的新文件规则已被用户删除；标签保留，仍算规则打的 |
| 对已有文件应用 | apply rules，任务 `apply-rules`；列出的改动 `ApplyPlan` | `file rule apply` | 对一个目录下已有的普通文件按新文件规则算一遍，用户挑选列出的改动后作为后台任务执行 |
| 改动的组 | `ApplyGroup`：补上 `add`、改写 `rewrite`、去掉 `remove`、覆盖非规则的标签 `overwrite`、硬链接的各条路径算出的不同 `links` | | 对已有文件应用时列出的改动按组分开，可以按组、子目录、文件挑选 |
| 来源 | `TagSource`；写入的一方声明的部分是 `TagOrigin` | | 文件标签是谁、什么时候、从哪里打上的 |
| 入口 | `Entry`，字段 `entry`，取值 `mount`（挂载）、`web`（网页）、`cli`（命令行）、`api`（接口） | | 来源里标签是从哪里写入的 |
| 来源的名字、说明、时间 | 字段 `source_name`（写标签的请求体里叫 `name`）、`note`、`at` | | 写入的一方自报的名字和说明（都可以为空），打上或最后一次改动的时间 |

## 挂载

| 中文 | 代码名 | 命令和网页 | 说明 |
|---|---|---|---|
| 挂载点 | `mountpoint` | `mount`、`umount` | 文件系统挂载到的那个本机目录（Windows 上也可以是盘符） |
| 允许其他用户访问 | `allow_other` | `mount --allow-other` | 挂载的选项：运行常驻进程的用户之外的人也能访问这个挂载。Windows 的挂载没有这个选项 |
| 内容保持最新 | `fresh_contents` | `mount --fresh-contents` | 挂载的选项：一直打开着的文件，在别的入口改了的内容也马上读得到。只在 Linux 上有；只读的挂载总是这样 |
| 挂载状态 | `MountStatus`，字段 `status` | | 列表里的一个挂载现在怎样，以系统里实际的为准：已挂载（`mounted`）、被外部卸载、没有挂上 |
| 被外部卸载 | 挂载状态的值 `UnmountedExternally`（`unmounted-externally`） | | 不是经常驻进程卸载的（用户在终端里卸载了，或系统把它卸了）：现在没有挂着，记录留在列表里 |
| 没有挂上 | 挂载状态的值 `NotMounted`（`not-mounted`），原因在 `error` | | 要自动挂载、常驻进程启动时没能挂上的挂载：记录留在列表里，写明原因；取消勾选自动挂载后从列表里去掉 |
| 重新挂载 | `remount` | `mounts remount` | 把没有挂着的挂载（被外部卸载、没有挂上）按记录里的选项再挂上 |
| 清除记录 | `forget` | `mounts forget` | 把没有挂着的挂载从列表里去掉；自动挂载的，本机配置里的记录也去掉 |
| 系统服务 | service，模块 `service` | `service install`、`service uninstall`、`service status`、`service start`、`service stop` | 登记给操作系统、由它在登录后（或开机时）启动的 `serve`；和“常驻进程”不是一回事：手工运行的 `serve` 也是常驻进程，但没有登记 |
| 自动挂载 | `auto_mount` | `mount --auto-mount`、`mounts auto` | 挂载的选项：记进本机配置，常驻进程启动时按记下的选项挂上 |
| 只在这次运行里有效 | `this_run_only` | | 前台运行的 `mount <目录>` 在命令行上给的挂载：不记进本机配置，不能勾选自动挂载，进程退出就没有了 |
| 访问方式 | 网页界面的一页（地址 `#mounts`） | | 用到文件的几种办法：挂载、WebDAV、网页；写明各自的地址、谁能连、要不要登录 |
| 本机配置 | 模块 `local_config`，记录 `AutoMounts`；环境变量 `FILESTORE_CONFIG_DIR` | | 这台机器自己的设置，放在用户配置目录里，不进元数据库；现在有要自动挂载的挂载和 WebDAV 开不开，每个文件系统一个文件，按元数据库的路径对应 |
