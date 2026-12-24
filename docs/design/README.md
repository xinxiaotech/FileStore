# 设计文档

状态：各文档是设计，只写意图；哪些已经做了、哪些没做见实现状态。

- 总览
  - [layering.md](layering.md) — 三层划分与层间接口
- 接口层
  - [interface-layer.md](interface-layer.md) — 文件系统与进程、CLI 需要的能力、待设计事项
- 命名层
  - [naming-layer.md](naming-layer.md) — inode、目录项、改名与删除时机、权限、打开的文件
  - [placement-rules.md](placement-rules.md) — 文件标签与放置规则：文件标签及来源、绑定、新文件规则
- 数据层
  - [data-layer.md](data-layer.md) — 数据模型、读写路径、整理、元数据表
  - [placement.md](placement.md) — 放置策略：副本要求、保底份数、缓存、读写策略
  - [reclaim.md](reclaim.md) — 回收：待删除表、租约、回收命令
  - [concurrency.md](concurrency.md) — 并发：blob 锁与缓冲、读的一致性
- 存储层
  - [storage-layer.md](storage-layer.md) — 驱动接口、错误分类、持久性约定、存储管理器、本地目录驱动
  - [segment-files.md](segment-files.md) — 段文件驱动：把 object 都存进少数几个大文件，格式、断电、合并、空间怎么显示
  - [external-drivers.md](external-drivers.md) — 外部驱动：说明文件、启用、进程、协议、测试命令、rclone 驱动
- 检查工具
  - [integrity.md](integrity.md) — 数据完整性：校验和、读路径上的校验、检查与修复、局限
  - （未设计）核对孤儿 blob、孤儿 object、指向不存在 blob 的记录
- 加密
  - [encryption.md](encryption.md) — 主密钥和数据密钥、备份、启用停用和轮换、元数据库快照的加密
- 控制面（与上面各层并列，不在数据路径上）
  - [locations.md](locations.md) — 存储位置管理：存储位置的状态，以及添加、只读、下线、上线、排空、移除
  - 驱动管理：[layering.md](layering.md) 的“驱动管理”一节；用户自己装的驱动见 [external-drivers.md](external-drivers.md)
  - [benchmark.md](benchmark.md) — 测速：存储位置测速、目录测速，量什么、临时数据怎么清理
- 测试与验证
  - [testing.md](testing.md) — 参照模型、随机测试、崩溃与故障注入、构建顺序、端到端场景
- 术语
  - [terms.md](terms.md) — 术语在文档、命令行、网页、代码、数据库里各叫什么
  - [renames.md](renames.md) — 第一个 release 之前改过的名字：旧名、新名、为什么
- 实现状态
  - [status.md](status.md) — 设计里还没做完的部分：部分完成与未做
- 界面
  - 网页界面的预期样子在 `web/ui` 的展示页里（`npm run dev` 后打开 `/showcase.html`），不是文档
- 测量
  - [measurements.md](measurements.md) — 一组粗略测量和发现的问题
