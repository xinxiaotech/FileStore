//! 命令行的定义：全局选项和各层子命令。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::files;

#[derive(Parser)]
#[command(name = "filestore", about = "把多个存储位置合成一个文件系统")]
pub struct Cli {
    /// 元数据库的路径，也就是文件系统的标识；不指定时用各平台的默认位置
    #[arg(long, env = "FILESTORE_DB", global = true)]
    pub db: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// 文件和目录的操作：ls、cat、put、mkdir、rm、mv 等
    #[command(subcommand)]
    File(files::FileCommand),
    /// 概况：存储位置、策略、数据量，以及还有什么要处理
    Status,
    /// 检查：逐份核对副本，找出丢失和损坏的并修复
    ///
    /// 核对大小和校验和，做完之后修复：隔离有问题的副本（这个 object 另有一份当下核对通过的副本时才
    /// 隔离，缓存副本也算），恢复又通过核对的被隔离的副本，然后调和。被隔离的副本不再算数，记录和
    /// 文件留着，用 maintain quarantine 查看和删除。一个存储位置一次丢失大量副本时暂停对它的修复。
    ///
    /// serve 或 mount 在运行时交给它作为后台任务执行。
    Check {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 后台任务
    #[command(subcommand)]
    Task(TaskCommand),
    /// 文件系统：创建、信息，和整个文件系统的设置
    #[command(subcommand)]
    Fs(FsCommand),
    /// 放置策略：默认策略、起了名字的副本要求、绑定
    #[command(subcommand)]
    Policy(crate::policy_cmd::PolicyCommand),
    /// 存储位置：添加、启用、上线和下线、排空、移除等
    #[command(subcommand)]
    Location(LocationCommand),
    /// 外部驱动：列出、启用、停用、测试
    #[command(subcommand)]
    Driver(crate::drivers_cmd::DriverCommand),
    /// 主密钥：备份、导入、换掉
    ///
    /// 加密的存储位置靠它打开；启用和停用加密用 location encrypt。
    #[command(subcommand)]
    Key(KeyCommand),
    /// 元数据库：路径、备份、快照、恢复、检查
    ///
    /// 它记录文件名、目录结构和文件在哪些存储位置，没有文件内容。
    #[command(subcommand)]
    Metadata(MetadataCommand),
    /// 维护：调和、回收、整理、等着删的和被隔离的副本等
    #[command(subcommand)]
    Maintain(MaintainCommand),
    /// 把文件系统挂载到一个目录，前台运行
    ///
    /// Windows 上是盘符，如 Z:。Ctrl-C 卸载。Linux 用 FUSE，macOS 用 macFUSE，Windows 用 WinFsp
    /// （需要带 winfsp 特性的版本）。有运行中的 serve 或 mount 时，改为请它挂载，命令立即返回。
    /// 前台运行时也会挂上本机配置里要自动挂载的挂载。
    Mount {
        mountpoint: PathBuf,
        /// 允许其他用户访问（需要 /etc/fuse.conf 启用 user_allow_other，超级用户除外）
        #[arg(long)]
        allow_other: bool,
        /// 文件一直打开着时，在别的挂载或用命令行改了的内容也马上读得到（只在 Linux 上有）
        ///
        /// 不加时要重新打开才保证读到新的。代价：每次在这个挂载上写一个文件，它缓存着的内容就全部
        /// 作废，边写边读同一个文件（例如数据库）会慢很多。只读挂载总是这样，不用加。
        #[arg(long)]
        fresh_contents: bool,
        /// 同时提供网页界面，监听这个地址（例如 127.0.0.1:8080）
        #[arg(long, value_name = "地址")]
        listen: Option<String>,
        /// 同时在网页界面的 /dav/ 下提供 WebDAV。默认不开，也可以在网页的“访问方式”页开关
        #[arg(long, requires = "listen")]
        webdav: bool,
        /// 只挂载文件系统里的这个目录，它在挂载点上就是根目录
        #[arg(long, default_value = "/")]
        subtree: String,
        /// 只读挂载
        #[arg(long)]
        read_only: bool,
        /// 记进本机配置，以后 serve 或 mount 启动时自动挂载（只能请运行中的 serve 或 mount 挂载时用）
        #[arg(long)]
        auto_mount: bool,
    },
    /// 卸载运行中的 serve 或 mount 挂载的目录
    ///
    /// 它从挂载列表里去掉，自动挂载的记录也去掉。
    Umount { mountpoint: PathBuf },
    /// 列出运行中的 serve 或 mount 的挂载和各自的状态
    ///
    /// 没有运行中的时列出本机配置里要自动挂载的。不是用 umount 卸载的（例如在终端里直接卸载了）仍留在
    /// 列表里，标为“被外部卸载”；要自动挂载、启动时没挂上的标为“没有挂上”并写明原因。这两种都可以
    /// 重新挂载或清除记录。
    Mounts {
        #[command(subcommand)]
        action: Option<MountsCommand>,
    },
    /// 不挂载，只运行网页界面和后台维护，Ctrl-C 退出
    Serve {
        /// 网页界面监听的地址
        #[arg(long, value_name = "地址", default_value = "127.0.0.1:8080")]
        listen: String,
        /// 同时在 /dav/ 下提供 WebDAV。默认不开，也可以在网页的“访问方式”页开关
        #[arg(long)]
        webdav: bool,
        /// 登录用的“用户名:密码”从这个文件的第一行读，代替环境变量 FILESTORE_AUTH
        #[arg(long, value_name = "文件")]
        auth_file: Option<PathBuf>,
    },
    /// 系统服务：让 serve 登录后（或开机时）自动启动
    #[command(subcommand)]
    Service(crate::service::ServiceCommand),
    /// 显示 FileStore 和其中第三方组件的许可
    Licenses,
    /// 排查问题用的底层命令
    #[command(subcommand, hide = true)]
    Debug(DebugCommand),
}

#[derive(Subcommand)]
pub enum TaskCommand {
    /// 列出后台任务：进行中的、排着的、定期的、最近结束的，以及上次检查
    ///
    /// 后台任务只在 serve 或 mount 里进行，这条命令转给它来回答。
    #[command(alias = "ls")]
    List,
}

#[derive(Subcommand)]
pub enum DebugCommand {
    /// blob（字节串）：直接读写数据层，建出的 blob 不属于任何文件
    #[command(subcommand)]
    Blob(BlobCommand),
}

/// 主密钥：每个文件系统一把，放在这台机器的本机配置里。加密的内容和元数据库快照都要靠它打开。
#[derive(Subcommand)]
pub enum KeyCommand {
    /// 加密现在怎样：主密钥在不在、备份确认过没有、各存储位置加密了没有
    ///
    /// 也说还剩多少没有换过来。
    Status,
    /// 备份主密钥：显示出来抄下，或者存成文件
    ///
    /// 还没有主密钥时先做一把。第一次的、新换的，存好之后要输入其中两组确认，才能用它。
    Backup {
        /// 存成这个新文件，不显示出来
        #[arg(long, value_name = "文件")]
        file: Option<PathBuf>,
        /// 另做一把新的，用来换掉现在的（之后用 key change 换上）。以前准备过、没有换上的不再用
        #[arg(long)]
        new: bool,
    },
    /// 确认备份存好了：照着存下的输入其中两组
    ///
    /// 从终端输入时会问是哪两组；从别处输入时一行一组，写成 第几组=内容，例如 3=XXXXX。
    Confirm,
    /// 导入主密钥的备份（换了机器、本机配置丢了时）
    ///
    /// 之后接入等着它的存储位置。从标准输入读，或者用 --file 指定存成的文件。
    Import {
        #[arg(long, value_name = "文件")]
        file: Option<PathBuf>,
    },
    /// 换上 key backup --new 准备好、确认过备份的新主密钥
    ///
    /// 平常只重新锁一遍，不动数据。
    Change {
        /// 旧的主密钥可能泄露了：另外给每个加密的存储位置换新的密钥、把已有的数据重写一遍、换掉旧的
        /// 元数据库快照
        #[arg(long)]
        leaked: bool,
        /// 现在的主密钥和它的备份都找不回来了：用新的重新开始。以前加密的读不出来，但都不删，以后找到旧的
        /// 主密钥，导入就能读
        #[arg(long, conflicts_with = "leaked")]
        lost: bool,
        /// 看过 --lost 说的有哪些读不出来，确定要重新开始
        #[arg(long, requires = "lost")]
        yes: bool,
    },
}

/// `location encrypt` 改成什么样。
#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq)]
pub enum EncryptTo {
    On,
    Off,
    /// 换一把新的密钥重写一遍
    Renew,
}

#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq)]
pub enum OnOff {
    On,
    Off,
}

#[derive(Subcommand)]
pub enum MountsCommand {
    /// 把一个没有挂着的挂载（被外部卸载、没有挂上）按原来的选项重新挂上
    Remount { mountpoint: PathBuf },
    /// 清除一个没有挂着的挂载的记录
    ///
    /// 自动挂载的记录也去掉。还挂着的要用 umount 卸载。
    Forget { mountpoint: PathBuf },
    /// 让列表里的一个挂载在 serve 或 mount 启动时自动挂载（on），或者不再自动挂载（off）
    ///
    /// 记在这台机器的本机配置里；off 只去掉记录，不卸载。没有运行中的 serve 或 mount 时只能 off。
    Auto { mountpoint: PathBuf, to: OnOff },
}

#[derive(Subcommand)]
pub enum FsCommand {
    /// 创建文件系统：新建元数据库并定下创建后不可改的参数
    Create {
        /// tile 大小（字节），创建后不可改
        ///
        /// 文件按它切成一段一段：读写、合并、压缩都以一段为单位。
        #[arg(long, value_name = "字节数", default_value_t = filestore_core::meta::DEFAULT_TILE_SIZE)]
        tile_size: u64,
        /// 根目录的 uid 和 gid，写成 UID:GID、用户名或用户名:组名；不指定时是运行本命令的用户
        ///
        /// 从网页、WebDAV、命令行新建的文件也用它。之后可以用 file chown 改根目录的。
        #[arg(long, value_name = "用户[:组]", value_parser = filestore_core::accounts::parse_with_group)]
        owner: Option<(u32, u32)>,
        /// 文件系统名称，只用来显示，可以之后用 fs set --name 改
        #[arg(long, value_name = "名称")]
        name: Option<String>,
    },
    /// 查看文件系统的信息，和整个文件系统的各项设置
    ///
    /// 没有设置过的写明用的是内置默认。
    Info,
    /// 修改整个文件系统的设置
    ///
    /// 现在的值看 fs info。写 default 就是去掉设置，用内置默认。
    #[command(group(clap::ArgGroup::new("setting").required(true).multiple(true)))]
    Set {
        /// 文件系统名称，只用来显示；空串清除
        #[arg(long, value_name = "名称", group = "setting")]
        name: Option<String>,
        /// 保留空间：可用空间不高于它的存储位置不再放新数据；存储位置自己设置了的按它自己的
        ///
        /// 写成大小（50GiB）、占总空间的比例（5%），或两者用逗号连起来（取较大者）；0 表示不保留。
        #[arg(long, value_name = "大小或比例", group = "setting")]
        reserve: Option<String>,
        /// 定期检查的周期；存储位置自己设置了的按它自己的
        ///
        /// 写成天数（30d 或 30）、小时数（36h），或 off（不定期检查）。每一轮读出最后核对时间早于周期的
        /// 副本核对，要把整份数据读出来：网盘上是流量和时间。
        #[arg(long, value_name = "周期", group = "setting")]
        check_every: Option<String>,
        /// 以后写入的数据要不要先试着压缩：on 或 off
        ///
        /// 省得下八分之一以上才压着存，照片、视频这样压不动的原样存。压着存的数据，写和读都多用一些
        /// 处理器。已有的数据不动，开或关都照样读得出来；想把以前写的也压上，用 maintain compact。
        #[arg(long, value_name = "on 或 off", group = "setting")]
        compression: Option<String>,
        /// 核对有效期：删一份副本之前要确认别的副本完好，最近这么久之内核对过的不再重读
        ///
        /// 写成天数（1d 或 1）、小时数（12h），0 表示每次都重读，最长 30 天。重读要把整份数据读出来：
        /// 网盘上是流量和时间。
        #[arg(long, value_name = "时长", group = "setting")]
        check_valid_for: Option<String>,
        /// 隔多久取一次元数据库快照：小时数（6h 或 6）、天数（1d），或 off（只在手动时做）；至少 1 小时
        #[arg(long, value_name = "间隔", group = "setting")]
        snapshot_every: Option<String>,
        /// 每个存储位置上留几份元数据库快照，1 到 1000
        #[arg(long, value_name = "份数", group = "setting")]
        snapshot_keep: Option<String>,
    },
}

/// 元数据库：记录文件名、目录结构和文件在哪些存储位置。只有它，没有文件内容。
#[derive(Subcommand)]
pub enum MetadataCommand {
    /// 显示当前使用的元数据库文件路径
    Path,
    /// 把元数据库备份到一个你指定的新文件（可以在使用中进行）
    ///
    /// 用 metadata restore 恢复。只有元数据，不含文件内容。放到存储位置里、自动清理的那种是快照，
    /// 见 metadata snapshot。有存储位置启用了加密时，备份也是加密的，恢复要主密钥。
    Backup {
        dest: PathBuf,
        /// 不加密：里面有全部文件名
        #[arg(long)]
        plain: bool,
    },
    /// 从元数据库备份恢复
    ///
    /// 校验后写成 --db 指定的新元数据库（该路径不能已存在）。文件内容在存储位置里，不受影响。
    Restore {
        source: PathBuf,
        /// 加密的备份要的主密钥，存成的文件；不给时从标准输入读
        #[arg(long, value_name = "文件")]
        master_key_file: Option<PathBuf>,
    },
    /// 检查一个元数据库文件是否完整（默认检查当前的）
    Check {
        file: Option<PathBuf>,
        /// 加密的备份要的主密钥，存成的文件；不给时用这台机器上的，没有时从标准输入读
        #[arg(long, value_name = "文件")]
        master_key_file: Option<PathBuf>,
    },
    /// 元数据库快照：放在各存储位置里、自动清理旧的
    #[command(subcommand)]
    Snapshot(SnapshotCommand),
}

#[derive(Subcommand)]
pub enum SnapshotCommand {
    /// 现在取一份快照，放到每个能接收新数据的存储位置
    ///
    /// 放好后读回核对，再清理更早的。serve 或 mount 在运行时交给它作为后台任务执行；它们也会按
    /// fs set --snapshot-every 的间隔自己做。
    Create {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 列出快照：设置、最近一次和下一次的时间，以及各存储位置上的
    ///
    /// 给了 --from 时不用元数据库，直接看那些目录里有哪些快照（元数据库丢失时用）。
    #[command(alias = "ls")]
    List {
        /// 存储位置的目录（本地目录驱动的根目录，里面有 metadata/），可以给几个
        #[arg(long, value_name = "目录")]
        from: Vec<PathBuf>,
    },
    /// 元数据库丢失时，从存储位置里的快照恢复
    ///
    /// 在给出的存储位置目录里找这个文件系统最新的、核对通过的快照，写成 --db 指定的新元数据库（该
    /// 路径不能已存在）。会丢失的：快照之后写入的数据，之后删除的文件的内容，以及之后被整理过的部分
    /// （文件内容没变也算：旧的存储已经回收）。
    Restore {
        /// 存储位置的目录（本地目录驱动的根目录，里面有 metadata/），可以给几个
        #[arg(long, value_name = "目录", required = true)]
        from: Vec<PathBuf>,
        /// 目录里有几个文件系统的快照时，指定用哪一个（文件系统 id）
        #[arg(long = "fs", value_name = "文件系统 id")]
        fs: Option<String>,
        /// 不用最新的，用名字是它的那一份（名字见 metadata snapshot list --from）
        #[arg(long, value_name = "快照名字")]
        snapshot: Option<String>,
        /// 加密的快照要的主密钥，存成的文件；不给时用这台机器上的，没有时从标准输入读
        #[arg(long, value_name = "文件")]
        master_key_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum LocationCommand {
    /// 列出存储位置：id、名字、驱动、期望状态、标签
    #[command(alias = "ls")]
    List,
    /// 接入并检查每个存储位置的状态：在线与否、空间
    Status,
    /// 查看一个存储位置：设置、状态、有多少数据，排空的进度
    ///
    /// 其中多少只有这一份，就是移除它会丢什么。
    Show { name: String },
    /// 添加存储位置
    ///
    /// 添加之后是待启用：什么都不往那里放，可以先设标签（location set），再用 location enable 启用。
    Add {
        name: String,
        /// 添加完马上启用
        #[arg(long)]
        enable: bool,
        /// 怎么存。本机的目录用 local-dir（每个 object 一个文件）或 local-segments（都接着写进少数几个大文件，
        /// 适合机械硬盘上的大量小文件和 exFAT 盘）；添加之后不能换。全部的见 driver list
        #[arg(long)]
        driver: String,
        /// 驱动的配置项，可重复，例如 -c path=/mnt/disk1；有哪些见 driver list
        #[arg(short, long = "config", value_name = "键=值")]
        config: Vec<String>,
        /// 加密：拿到这块盘或这个账号的人看不到内容和文件名。经过网络的驱动默认加密。第一次用要先备份
        /// 主密钥（key backup）
        #[arg(long)]
        encrypt: bool,
        /// 不加密
        #[arg(long, conflicts_with = "encrypt")]
        no_encrypt: bool,
    },
    /// 设置存储位置的标签、保留空间、定期检查周期、离线后要不要自动上线
    ///
    /// 改标签之前先给出预览：要复制多少、从哪里到哪里，哪些搬不走。
    #[command(group(clap::ArgGroup::new("setting").required(true).multiple(true)))]
    Set {
        name: String,
        /// 标签，可重复，例如 --tag media=ssd；给出任何一个时整体替换
        #[arg(long = "tag", value_name = "键=值", group = "setting")]
        tags: Vec<String>,
        /// 去掉全部标签（和 --tag 一起用时就是整体替换成那些）
        #[arg(long, group = "setting")]
        clear_tags: bool,
        /// 这个存储位置自己的保留空间：可用空间不高于它时不再往这里放新数据
        ///
        /// 写成大小（50GiB、512MiB）、占总空间的比例（5%），或两者用逗号连起来（取较大者）；0 表示
        /// 不保留；default 是去掉自己的，和整个文件系统一样。
        #[arg(long, value_name = "大小或比例", group = "setting")]
        reserve: Option<String>,
        /// 这个存储位置自己的定期检查周期：天数（30d）、小时数（36h），或 off（不定期检查）
        ///
        /// 不定期检查时，这里长期不读的数据坏了不会被发现。default 是去掉自己的，和整个文件系统一样。
        #[arg(long, value_name = "周期", group = "setting")]
        check_every: Option<String>,
        /// 离线后自动上线：on（默认）或 off
        ///
        /// 打开时，不是用户下线的存储位置离线之后，又能访问、确认还是它自己，过一会儿就自动上线；关掉时
        /// 等用户上线。用户下线的总是等用户上线。
        #[arg(long, value_name = "on 或 off", group = "setting")]
        auto_online: Option<OnOff>,
        /// 只预览改标签，不改
        #[arg(long, conflicts_with_all = ["reserve", "check_every", "auto_online"])]
        dry_run: bool,
    },
    /// 改名
    Rename { name: String, new_name: String },
    /// 启用：可以往这里放新数据
    ///
    /// 先给出预览：要往这里复制多少。
    Enable {
        name: String,
        /// 只预览，不启用
        #[arg(long)]
        dry_run: bool,
    },
    /// 设为只读：不再往这里放新数据，已有的照样读
    ReadOnly { name: String },
    /// 下线：不再读写它，直到 location online
    Offline { name: String },
    /// 上线：重新接入并核对身份标记，一致才恢复使用
    ///
    /// 下线的回到下线之前的期望状态（启用或只读）。不是用户下线、只是离线了的，又能访问之后过一会儿会
    /// 自动上线；不想等，或者用 location set --auto-online off 关掉了的，也这样上线。
    Online { name: String },
    /// 排空：把这里的数据都搬到别的存储位置，之后可以移除
    ///
    /// 先给出预览：要复制多少，哪些搬不走。在后台进行，进度看 location show。
    Drain {
        name: String,
        /// 这次排空不用备用存储位置
        ///
        /// 保底份数需要、别处放不下的副本留在这里，排空不会完成。不给时可以用；正在排空的再排空一次就改
        /// 这一项。
        #[arg(long)]
        no_fallback: bool,
        /// 只预览，不排空
        #[arg(long)]
        dry_run: bool,
    },
    /// 取消排空：回到排空之前的期望状态（启用或只读）
    ///
    /// 已经搬走的数据不再搬回。
    CancelDrain { name: String },
    /// 测速：看大文件和小文件的读写大约有多快、适合放什么
    ///
    /// 直接在这个存储位置上写、读一些临时数据，一般不到一分钟，测完删掉。
    Benchmark {
        name: String,
        /// 只显示上次测速的结果，不测
        #[arg(long)]
        last: bool,
        /// 存储位置在网络上时，确认可以占用流量（不加时说明最多要多少，不开始）
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        wait: NoWait,
    },
    /// 启用（on）、停用（off）加密，或者换一把新的密钥（renew）
    ///
    /// 之后写进去的马上用新的方式，已有的由 serve 或 mount 在后台一份份重写，期间照常读写。
    Encrypt {
        name: String,
        to: EncryptTo,
        /// 停用最后一个加密的存储位置时要加：之后放到各存储位置的元数据库快照也不加密
        #[arg(long)]
        yes: bool,
    },
    /// 移除存储位置的记录，不动里面的文件
    ///
    /// 默认要求已经排空，并且没有副本要求或备用存储位置点名它。这里被隔离的副本不挡移除，它们的记录
    /// 一并丢掉，文件留着（有几份先用 location show 查看）。
    #[command(alias = "rm")]
    Remove {
        name: String,
        /// 强制移除：即使这里还有副本、还被点名
        ///
        /// 只在这里有副本的数据从此读不到，点名它的条目靠剩下的凑份数，凑不满就未达成。不带 --yes 时
        /// 只列出会丢什么、要往别处补多少，不移除。
        #[arg(long)]
        force: bool,
        /// 看过会丢什么，确认强制移除
        #[arg(long, requires = "force")]
        yes: bool,
        /// 只列出强制移除会怎样，不移除
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum BlobCommand {
    /// 创建 blob，打印它的 id
    Create,
    /// 列出 blob
    #[command(alias = "ls")]
    List,
    /// 查看长度
    Length { id: String },
    /// 读取并写到标准输出（或 --out 指定的文件）
    Read {
        id: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// 读取的字节数，默认读到末尾
        #[arg(long)]
        length: Option<u64>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 从标准输入（或 --file 指定的文件）写入，结束时刷出
    Write {
        id: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// 改变长度
    Truncate { id: String, length: u64 },
    /// 删除
    Delete { id: String },
}

#[derive(Subcommand)]
pub enum MaintainCommand {
    /// 调和：让每个 object 的副本符合策略，补缺的，满足后移除多余的
    ///
    /// serve 或 mount 会自己做；在运行时交给它作为后台任务执行。
    Reconcile {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 回收：物理删除已到期的待删除 object
    ///
    /// 删掉的文件、搬走的副本先留一段时间（宽限期）才到期，让正在读它们的程序读完。serve 或 mount
    /// 会自己做；在运行时交给它作为后台任务执行。
    Reclaim {
        /// 不等宽限期，把还没到期的也现在就删
        ///
        /// 只加它时先列出有多少，不删；加上 --yes 才删。正在读它们的程序可能读到错误。
        #[arg(long)]
        now: bool,
        /// 只把这个存储位置上的提前（配合 --now）
        #[arg(long, requires = "now", value_name = "存储位置")]
        location: Option<String>,
        /// 确认现在就删（配合 --now）
        #[arg(long, requires = "now")]
        yes: bool,
        /// 只提前先列出来看过的那些：照抄列出时给的时间（配合 --yes）
        ///
        /// 是到期不晚于这个时间（毫秒时间戳）的。不写就是执行时等着的全部。
        #[arg(long, value_name = "时间", requires = "yes")]
        until: Option<u64>,
        #[command(flatten)]
        wait: NoWait,
    },
    /// 整理：把反复小块改写留下的碎的 object 合并成完整的
    ///
    /// 看遍整个文件系统，达到触发条件的 tile 合并成互不重叠的完整 object（刷出之后也会顺带做）。压缩
    /// 开着时，原来没有压缩、压得动的数据也压缩了重写，一天之内改过的先不动。serve 或 mount 在运行时
    /// 交给它作为后台任务执行。
    Compact {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 重写副本：启用、停用加密或换了密钥之后，把以前写的副本换成现在的方式
    ///
    /// serve 或 mount 会自己做；在运行时交给它作为后台任务执行。
    Rewrite {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 合并：腾出删掉了、还占着的空间（用段文件驱动的存储位置）
    ///
    /// 段文件驱动把 object 接着写进大文件，删掉之后空间还占着，合并才腾得出来：把几个大文件里还在用的抄进新的，
    /// 再删掉旧的。serve 或 mount 会自己做，等用不着的占到一半，快没有空间时占到一成；这条命令不管占多少，
    /// 删掉了的全部腾出来。不带存储位置就是全部。要先有地方抄，最多约 1 GiB。删掉的文件过了宽限期、回收
    /// 之后才算删掉了。serve 或 mount 在运行时交给它作为后台任务执行。
    Merge {
        /// 只合并这个存储位置
        #[arg(value_name = "存储位置")]
        location: Option<String>,
        #[command(flatten)]
        wait: NoWait,
    },
    /// 等待确认的副本：该删，但要等别的存储位置上线、确认那里的副本完好
    #[command(subcommand)]
    Waiting(WaitingCommand),
    /// 被隔离的副本：检查发现丢失或损坏的，不再算数
    #[command(subcommand)]
    Quarantine(QuarantineCommand),
    /// 继续修复一个暂停了自动修复的存储位置
    ///
    /// 它一次丢失了大量副本，确认那些副本真的丢了之后用；路径或挂载出了问题的，应该先修好再重新检查。
    /// 它上面暂缓修复的副本按修复的规则处理：重新读一遍，这个 object 另有一份当下通过的副本才隔离；
    /// 然后解除暂停，接着调和。
    ResumeRepair {
        /// 存储位置的名字
        #[arg(value_name = "存储位置")]
        location: String,
    },
    /// 解除恢复后保护，不等没查到的存储位置
    ///
    /// 元数据库从快照或备份恢复之后，检查查过全部存储位置之前不删除任何 object 文件、不移除任何副本；
    /// 有存储位置再也接不上时用它。不带 --yes 时只说明后果，不解除。
    ReleaseRecoveryHold {
        /// 确认解除
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum WaitingCommand {
    /// 列出等待确认的副本：在等哪个存储位置，份数、大小和涉及的文件
    ///
    /// 上线之后会自动确认并删除。
    #[command(alias = "ls")]
    List,
    /// 不等一个离线的存储位置上线，把等它的副本直接删掉
    ///
    /// 它上面的副本不经核对就算数，在线的副本照样先读出来核对。默认只删到期的缓存副本。不带 --confirm
    /// 时只说明会删掉什么、删完之后多少文件只剩那个存储位置上的副本，并给出确认码。那个存储位置已经
    /// 坏了的，不要用它，应当强制移除（location remove --force）。serve 或 mount 在运行时交给它作为
    /// 后台任务执行。
    Delete {
        /// 不等哪个存储位置
        #[arg(value_name = "存储位置")]
        location: String,
        /// 也删多余的副本
        #[arg(long)]
        surplus: bool,
        /// 不删到期的缓存副本
        #[arg(long, requires = "surplus")]
        no_cache: bool,
        /// 确认删除：照抄说明里给的确认码。那之后等待确认的副本变了就不删，要重新看
        #[arg(long, value_name = "确认码")]
        confirm: Option<String>,
    },
}

/// 交给常驻进程的维护任务要不要等它做完。
#[derive(clap::Args, Clone, Copy)]
pub struct NoWait {
    /// 交给运行中的 serve 或 mount 之后立刻返回，不等它做完
    ///
    /// 进度和结果用 task list 或网页的任务页查看。没有 serve 或 mount 在运行时不能用。
    #[arg(long)]
    pub no_wait: bool,
}

#[derive(Subcommand)]
pub enum QuarantineCommand {
    /// 列出被隔离的副本：所在的存储位置、所属的文件、原因、占用，以及补齐了没有
    #[command(alias = "ls")]
    List,
    /// 删除被隔离的副本
    ///
    /// 损坏的副本的文件交给待删除，过了宽限期删掉；丢失的副本只删记录。
    ///
    /// 给出 object 和存储位置删一份，或者用 --all 删全部（可以用 --location 限定在一个
    /// 存储位置上）。不带 --yes 时只说明会删掉什么，不删。
    Delete {
        /// 要删的那一份属于哪个 object（列表里的 id）
        #[arg(requires = "location", conflicts_with_all = ["all", "on"])]
        object: Option<String>,
        /// 要删的那一份在哪个存储位置上
        #[arg(value_name = "存储位置")]
        location: Option<String>,
        /// 删除全部被隔离的副本
        #[arg(long, required_unless_present = "object")]
        all: bool,
        /// 和 --all 一起用：只删这个存储位置上的
        #[arg(long = "location", value_name = "存储位置", requires = "all")]
        on: Option<String>,
        /// 确认删除
        #[arg(long)]
        yes: bool,
    },
}

/// 命令的定义。说明写在文档注释里，折行处 clap 会加一个空格：中文之间的去掉。
pub fn command() -> clap::Command {
    tidied(<Cli as clap::CommandFactory>::command())
}

fn tidied(c: clap::Command) -> clap::Command {
    let text = |s: Option<&clap::builder::StyledStr>| s.map(|s| joined(&s.to_string()));
    let (about, long) = (text(c.get_about()), text(c.get_long_about()));
    let c = c.mut_args(|a| {
        let (help, long) = (text(a.get_help()), text(a.get_long_help()));
        let a = help.into_iter().fold(a, |a, h| a.help(h));
        long.into_iter().fold(a, |a, h| a.long_help(h))
    });
    let c = about.into_iter().fold(c, |c, h| c.about(h));
    long.into_iter()
        .fold(c, |c, h| c.long_about(h))
        .mut_subcommands(tidied)
}

fn joined(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let wide = |i: usize| chars.get(i).is_some_and(|c| !c.is_ascii());
    let kept = chars.iter().enumerate().filter(|&(i, c)| {
        let stop = i > 0 && "。，：；、（）".contains(chars[i - 1]);
        *c != ' ' || i == 0 || !(stop || wide(i - 1) && wide(i + 1))
    });
    kept.map(|(_, c)| *c).collect()
}

/// 一条命令在哪里做。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// 在这个进程里：只查看，或者只改设置（常驻进程每次重新读它们）。
    Here,
    /// 在这个进程里，要改动文件、目录或数据：有常驻进程时拒绝。
    HereAlone,
    /// 有常驻进程就转给它；没有时在这个进程里，只查看。
    Daemon,
    /// 有常驻进程就转给它；没有时在这个进程里，要改动文件、目录或数据。
    DaemonOrAlone,
}

impl Command {
    /// 每条命令都要列出来，不用 `_`：加了命令而忘了说怎么做，编译不过。转给常驻进程的在
    /// `daemon_commands.rs` 的 `Service::run` 里执行。
    pub fn way(&self) -> Way {
        use crate::drivers_cmd::DriverCommand as V;
        use crate::policy_cmd::{BindingCommand as N, PolicyCommand as O, RequirementCommand as Q};
        use crate::rules_cmd::RuleCommand as R;
        use Way::*;
        use files::{FileCommand as F, TagCommand as T, XattrCommand as A};
        use {BlobCommand as B, FsCommand as S, KeyCommand as K, LocationCommand as L};
        use {MaintainCommand as M, MetadataCommand as D, MountsCommand as P};
        use {SnapshotCommand as H, WaitingCommand as W};
        match self {
            Self::Status | Self::Task(TaskCommand::List) => Daemon,
            Self::Check { .. } => DaemonOrAlone,
            Self::Fs(S::Create { .. } | S::Info | S::Set { .. }) => Here,
            Self::Policy(
                O::Show
                | O::Set { .. }
                | O::Requirement(Q::List | Q::Add { .. } | Q::Set { .. } | Q::Remove { .. })
                | O::Binding(
                    N::List | N::Add { .. } | N::Set { .. } | N::Move { .. } | N::Remove { .. },
                ),
            ) => Here,
            Self::Driver(V::List | V::Enable { .. } | V::Disable { .. } | V::Test { .. }) => Here,
            Self::Serve { .. } | Self::Licenses => Here,
            // 找操作系统；Windows 上停止时再把 stop 转给常驻进程。
            Self::Service(_) => Here,
            // 没有常驻进程时，自己就是常驻进程：那时独占。
            Self::Mount { .. } => Daemon,
            // 没有常驻进程时报错；看和去掉自动挂载的记录除外，那是本机配置。
            Self::Umount { .. }
            | Self::Mounts {
                action: None | Some(P::Remount { .. } | P::Forget { .. } | P::Auto { .. }),
            } => Daemon,
            // 旧内容什么时候合并掉，只有常驻进程知道。
            Self::Key(K::Status) => Daemon,
            Self::Key(K::Backup { .. } | K::Confirm) => Here,
            // 要用接入着的存储位置。
            Self::Key(K::Import { .. } | K::Change { .. }) => DaemonOrAlone,
            // 改设置的在这里改记录；要预览的另外请常驻进程算（见 `preview_first`）。
            Self::Location(
                L::Add { .. }
                | L::List
                | L::Rename { .. }
                | L::CancelDrain { .. }
                | L::ReadOnly { .. }
                | L::Offline { .. }
                | L::Set { dry_run: false, .. }
                | L::Enable { dry_run: false, .. }
                | L::Drain { dry_run: false, .. }
                | L::Benchmark { last: true, .. },
            ) => Here,
            Self::Location(
                L::Status
                | L::Show { .. }
                | L::Online { .. }
                | L::Set { dry_run: true, .. }
                | L::Enable { dry_run: true, .. }
                | L::Drain { dry_run: true, .. }
                | L::Remove { dry_run: true, .. }
                | L::Remove {
                    force: true,
                    yes: false,
                    ..
                },
            ) => Daemon,
            Self::Location(L::Remove { .. }) => HereAlone,
            // 测速往存储位置里写临时数据。
            Self::Location(L::Encrypt { .. } | L::Benchmark { last: false, .. }) => DaemonOrAlone,
            Self::Metadata(D::Snapshot(H::List { from })) if from.is_empty() => Daemon,
            // 给了目录的不用元数据库，元数据库可能已经丢了。
            Self::Metadata(
                D::Path
                | D::Restore { .. }
                | D::Check { .. }
                | D::Snapshot(H::List { .. } | H::Restore { .. }),
            ) => Here,
            Self::Metadata(D::Backup { .. }) => Daemon,
            // 往存储位置里放快照、清理更早的。
            Self::Metadata(D::Snapshot(H::Create { .. })) => DaemonOrAlone,
            // 解除恢复后保护只改一个设置。
            Self::Maintain(M::ReleaseRecoveryHold { .. }) => Here,
            Self::Maintain(
                M::Waiting(W::List | W::Delete { confirm: None, .. })
                | M::Reclaim {
                    now: true,
                    yes: false,
                    ..
                }
                | M::Quarantine(QuarantineCommand::List),
            ) => Daemon,
            Self::Maintain(
                M::Waiting(W::Delete { .. })
                | M::Reclaim { .. }
                | M::Reconcile { .. }
                | M::Compact { .. }
                | M::Rewrite { .. }
                | M::Merge { .. }
                | M::Quarantine(QuarantineCommand::Delete { .. })
                | M::ResumeRepair { .. },
            ) => DaemonOrAlone,
            Self::Debug(DebugCommand::Blob(c)) => match c {
                B::List | B::Length { .. } | B::Read { .. } => Daemon,
                B::Create | B::Write { .. } | B::Truncate { .. } | B::Delete { .. } => {
                    DaemonOrAlone
                }
            },
            // 测这台机器上的普通目录：和元数据库没有关系。
            Self::File(F::Benchmark { mounted: true, .. }) => Here,
            Self::File(
                F::Ls { .. }
                | F::Stat { .. }
                | F::Cat { .. }
                | F::Xattr(A::Get { .. } | A::List { .. })
                | F::Tag(T::List { .. })
                | F::Rule(R::List | R::Show { .. } | R::Apply { dry_run: true, .. }),
            ) => Daemon,
            Self::File(
                F::Mkdir { .. }
                | F::Put { .. }
                | F::Rm { .. }
                | F::Rmdir { .. }
                | F::Mv { .. }
                | F::Ln { .. }
                | F::Chmod { .. }
                | F::Chown { .. }
                | F::Truncate { .. }
                | F::Xattr(A::Set { .. } | A::Remove { .. })
                | F::Tag(T::Set { .. } | T::Remove { .. })
                | F::Benchmark { mounted: false, .. }
                | F::Rule(
                    R::Set { .. }
                    | R::Remove { .. }
                    | R::Attach { .. }
                    | R::Apply { dry_run: false, .. },
                ),
            ) => DaemonOrAlone,
        }
    }
}

pub type Failure = String;

#[cfg(test)]
mod tests {
    use super::*;

    /// 命令列表里每条只有一句，细节在各自的 --help 里。
    #[test]
    fn every_command_has_a_one_line_summary() {
        fn check(c: &clap::Command, path: &str) {
            for s in c.get_subcommands().filter(|s| s.get_name() != "help") {
                let path = format!("{path} {}", s.get_name());
                let about = s.get_about().map(|a| a.to_string()).unwrap_or_default();
                assert!(!about.is_empty(), "{path} 没有说明");
                assert!(!about.contains('。'), "{path} 不止一句：{about}");
                assert!(about.chars().count() <= 50, "{path} 太长：{about}");
                check(s, &path);
            }
        }
        let c = command();
        c.clone().debug_assert();
        check(&c, "filestore");
    }

    #[test]
    fn wrapped_help_has_no_spaces_between_chinese_characters() {
        assert_eq!(
            joined("写成 5% 或 两者，第一行 第二行"),
            "写成 5% 或两者，第一行第二行"
        );
    }
}
