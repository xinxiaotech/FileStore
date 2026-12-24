//! 命令行的定义：全局选项和各层子命令。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::files;

const DEFAULT_TILE_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Parser)]
#[command(name = "filestore", about = "多存储位置的虚拟文件存储")]
pub struct Cli {
    /// 元数据库的路径，也就是文件系统的标识；不指定时用各平台的默认位置
    #[arg(long, env = "FILESTORE_DB", global = true)]
    pub db: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// 文件系统
    #[command(subcommand)]
    Fs(FsCommand),
    /// 存储位置
    #[command(subcommand)]
    Location(LocationCommand),
    /// 外部驱动：列出、启用、停用、测试
    #[command(subcommand)]
    Driver(crate::drivers_cmd::DriverCommand),
    /// 元数据库：路径、备份、恢复、检查
    #[command(subcommand)]
    Metadata(MetadataCommand),
    /// blob（字节串）
    #[command(subcommand)]
    Blob(BlobCommand),
    /// 维护
    #[command(subcommand)]
    Maintain(MaintainCommand),
    /// 把文件系统挂载到一个目录（Windows 上是盘符，如 Z:），前台运行；Ctrl-C 卸载
    ///
    /// Linux 用 FUSE，macOS 用 macFUSE，Windows 用 WinFsp（需要带 winfsp 特性的版本）。
    /// 有运行中的 serve 或 mount 时，改为请它挂载，命令立即返回。前台运行时也会挂上
    /// 本机配置里要自动挂载的挂载。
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
        #[arg(long)]
        web: Option<String>,
        /// 网页界面同时在 /dav/ 下提供 WebDAV。默认不开，也可以在网页的“访问方式”页开关
        #[arg(long, requires = "web")]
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
    /// 卸载运行中的 serve 或 mount 挂载的目录，并把它从挂载列表里去掉（自动挂载的记录也去掉）
    Umount { mountpoint: PathBuf },
    /// 列出运行中的 serve 或 mount 的挂载和各自的状态；没有运行中的时列出本机配置里要自动挂载的
    ///
    /// 不是用 umount 卸载的（例如在终端里直接卸载了）仍留在列表里，标为“被外部卸载”；要自动挂载、
    /// 启动时没挂上的标为“没有挂上”并写明原因。这两种都可以重新挂载或清除记录。
    Mounts {
        #[command(subcommand)]
        action: Option<MountsCommand>,
    },
    /// 不挂载，只运行后台维护和网页界面，Ctrl-C 退出
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: String,
        /// 同时在 /dav/ 下提供 WebDAV。默认不开，也可以在网页的“访问方式”页开关
        #[arg(long)]
        webdav: bool,
    },
    /// 主密钥：备份、导入、换掉。加密的存储位置靠它打开；启用和停用加密用 location encrypt
    #[command(subcommand)]
    Key(KeyCommand),
    /// 文件和目录的操作：ls、cat、put、mkdir、rm、mv 等
    #[command(subcommand)]
    File(files::FileCommand),
}

/// 主密钥：每个文件系统一把，放在这台机器的本机配置里。加密的内容和元数据库快照都要靠它打开。
#[derive(Subcommand)]
pub enum KeyCommand {
    /// 加密现在怎样：主密钥在不在、备份确认过没有、各存储位置加密了没有、还剩多少没有换过来
    Status,
    /// 备份主密钥：显示出来抄下，或者存成文件；还没有主密钥时先做一把。第一次的、新换的，存好之后要
    /// 输入其中两组确认，才能用它
    Backup {
        /// 存成这个新文件，不显示出来
        #[arg(long, value_name = "文件")]
        file: Option<PathBuf>,
        /// 另做一把新的，用来换掉现在的（之后用 key change 换上）。以前准备过、没有换上的不再用
        #[arg(long)]
        new: bool,
    },
    /// 确认备份存好了：照着存下的输入其中两组。从终端输入时会问是哪两组；从别处输入时一行一组，写成
    /// 第几组=内容，例如 3=XXXXX
    Confirm,
    /// 导入主密钥的备份（换了机器、本机配置丢了时），之后接入等着它的存储位置。从标准输入读，或者用
    /// --file 指定存成的文件
    Import {
        #[arg(long, value_name = "文件")]
        file: Option<PathBuf>,
    },
    /// 换上 key backup --new 准备好、确认过备份的新主密钥。平常只重新锁一遍，不动数据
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

#[derive(Subcommand)]
pub enum MountsCommand {
    /// 把一个没有挂着的挂载（被外部卸载、没有挂上）按原来的选项重新挂上
    Remount { mountpoint: PathBuf },
    /// 清除一个没有挂着的挂载的记录，自动挂载的记录也去掉（还挂着的要用 umount 卸载）
    Forget { mountpoint: PathBuf },
    /// 让列表里的一个挂载在 serve 或 mount 启动时自动挂载（记进本机配置）；--off 取消
    ///
    /// 没有运行中的 serve 或 mount 时只能 --off：直接从本机配置里去掉这条记录。
    Auto {
        mountpoint: PathBuf,
        /// 不再自动挂载：从本机配置里去掉它的记录，不卸载
        #[arg(long)]
        off: bool,
    },
}

#[derive(Subcommand)]
pub enum FsCommand {
    /// 创建文件系统：新建元数据库并定下创建后不可改的参数
    Create {
        /// tile 大小（字节），创建后不可改
        #[arg(long, default_value_t = DEFAULT_TILE_SIZE)]
        tile_size: u64,
        /// 文件系统的所有者，写成 UID 或 UID:GID（只写 UID 时 GID 同它）。
        /// 根目录和网页、WebDAV、命令行新建的文件都归它；不指定时是运行本命令的用户
        #[arg(long, value_parser = parse_owner)]
        owner: Option<(u32, u32)>,
        /// 文件系统名称，只用来显示（网页界面的外框和设置页），可以之后用 fs name 改
        #[arg(long)]
        name: Option<String>,
    },
    /// 查看文件系统信息
    Info,
    /// 查看或修改文件系统名称（不带名称时显示当前的；空串清除）
    Name { name: Option<String> },
    /// 查看或设置文件系统级的保留空间：存储位置自己没有设置时用它（不带参数时显示当前的）。
    /// 写成大小（50GiB）、占总空间的比例（5%），或两者用逗号连起来（取较大者）；0 表示不保留
    Reserve {
        #[arg(value_name = "大小或比例", conflicts_with = "builtin")]
        value: Option<String>,
        /// 去掉文件系统级的设置，用内置默认
        #[arg(long)]
        builtin: bool,
    },
    /// 查看或设置文件系统级的定期检查周期：存储位置自己没有设置时用它（不带参数时显示当前的）。
    /// 写成天数（30d 或 30）、小时数（36h），或 off（不定期检查）。常驻进程按轮做定期检查，
    /// 每轮读出最后核对时间早于周期的副本核对，要把整份数据读出来：网盘上是流量和时间
    CheckEvery {
        #[arg(value_name = "周期", conflicts_with = "builtin")]
        value: Option<String>,
        /// 去掉文件系统级的设置，用内置默认（每 30 天）
        #[arg(long)]
        builtin: bool,
    },
    /// 查看或设置压缩：以后写入的数据要不要先试着压缩（不带参数时显示当前的）。省得下八分之一以上
    /// 才压着存，照片、视频这样压不动的原样存。压着存的数据，写和读都多用一些处理器。已有的数据不动，开或关都照样读得出来；
    /// 想把以前写的也压上，用 maintain compact
    Compression {
        #[arg(value_name = "on 或 off", conflicts_with = "builtin")]
        value: Option<String>,
        /// 改回内置默认（开）
        #[arg(long)]
        builtin: bool,
    },
    /// 查看或设置确认有效期：删一份副本之前要确认别的副本完好，最近这么久之内核对过的不再重读
    /// （不带参数时显示当前的）。写成天数（1d 或 1）、小时数（12h），0 表示每次都重读，最长 30 天。
    /// 重读要把整份数据读出来：网盘上是流量和时间
    ConfirmWindow {
        #[arg(value_name = "时长", conflicts_with = "builtin")]
        value: Option<String>,
        /// 改回内置默认（1 天）
        #[arg(long)]
        builtin: bool,
    },
    /// 查看或设置文件系统级设置（策略的几个部分，没有绑定给出时用）和备用存储位置
    /// （不带任何选项时显示当前的）。改动先给出预览
    Policy {
        #[command(flatten)]
        parts: Box<crate::policy_cmd::PartArgs>,
        /// 备用存储位置：预期位置和写缓存凑不够保底份数时（存储位置离线、写满，或按配置就不够）
        /// 临时放副本的存储位置，写成 标签=值，几个条件用逗号分隔、全部符合才算；
        /// 预期位置补上之后那里的副本会淘汰。空串表示不用（默认）：凑不够时写入失败
        #[arg(long)]
        fallback: Option<String>,
        /// 备用存储位置直接点名：写名字，可重复。记的是存储位置本身，之后改名不受影响
        #[arg(long, value_name = "存储位置", conflicts_with = "fallback")]
        fallback_at: Vec<String>,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
    /// 起了名字的副本要求：被预期位置、读缓存、写缓存引用
    #[command(subcommand)]
    Requirement(crate::policy_cmd::RequirementCommand),
    /// 绑定：带着某些文件标签的文件用哪些策略部分，按顺序各部分取第一条命中的
    #[command(subcommand)]
    Binding(crate::policy_cmd::BindingCommand),
}

/// 元数据库：记录文件名、目录结构和文件在哪些存储位置。只有它，没有文件内容。
#[derive(Subcommand)]
pub enum MetadataCommand {
    /// 显示当前使用的元数据库文件路径
    Path,
    /// 把元数据库备份到一个你指定的新文件（可以在使用中进行），用 metadata restore 恢复。只有元数据，
    /// 不含文件内容。放到存储位置里、自动清理的那种是快照，见 metadata snapshot
    ///
    /// 有存储位置启用了加密时，备份也是加密的，恢复要主密钥。
    Backup {
        dest: PathBuf,
        /// 不加密：里面有全部文件名
        #[arg(long)]
        plain: bool,
    },
    /// 从元数据库备份恢复：校验后写成 --db 指定的新元数据库（该路径不能已存在）。
    /// 文件内容在存储位置里，不受影响
    Restore {
        source: PathBuf,
        /// 加密的备份要的主密钥，存成的文件；不给时从标准输入读
        #[arg(long, value_name = "文件")]
        master_key_file: Option<PathBuf>,
    },
    /// 检查一个元数据库文件是否完整（默认检查当前的）
    Verify {
        file: Option<PathBuf>,
        /// 加密的备份要的主密钥，存成的文件；不给时用这台机器上的，没有时从标准输入读
        #[arg(long, value_name = "文件")]
        master_key_file: Option<PathBuf>,
    },
    /// 现在取一份元数据库快照，放到每个能接收新数据的存储位置（读回核对，再清理更早的）。
    /// serve 或 mount 在运行时交给它作为后台任务执行；它们也会按 snapshot-every 的间隔自己做
    Snapshot {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 元数据库快照：设置、最近一次的结果、下一次的时间，以及各存储位置上的快照。
    /// serve 或 mount 在运行时转给它回答
    Snapshots,
    /// 查看或设置元数据库快照的间隔（不带参数时显示当前的）：小时数（6h 或 6）、天数（1d），
    /// 或 off（不定期做，只在手动时做）。至少 1 小时
    SnapshotEvery {
        #[arg(value_name = "间隔", conflicts_with = "builtin")]
        value: Option<String>,
        /// 去掉设置，用内置默认（每 6 小时）
        #[arg(long)]
        builtin: bool,
    },
    /// 查看或设置每个存储位置上留几份元数据库快照（不带参数时显示当前的），1 到 1000
    SnapshotKeep {
        #[arg(value_name = "份数", conflicts_with = "builtin")]
        value: Option<usize>,
        /// 去掉设置，用内置默认（8 份）
        #[arg(long)]
        builtin: bool,
    },
    /// 元数据库丢失时，从存储位置里的快照恢复：在给出的存储位置目录里找这个文件系统最新的、
    /// 核对通过的快照，写成 --db 指定的新元数据库（该路径不能已存在）。会丢失的：快照之后写入的数据，
    /// 之后删除的文件的内容，以及之后被整理过的部分（文件内容没变也算：旧的存储已经回收）
    Recover {
        /// 存储位置的目录（本地目录驱动的根目录，里面有 metadata/），可以给几个
        #[arg(long = "from", value_name = "目录", required = true)]
        from: Vec<PathBuf>,
        /// 目录里有几个文件系统的快照时，指定用哪一个（文件系统 id）
        #[arg(long = "fs", value_name = "文件系统 id")]
        fs: Option<String>,
        /// 不用最新的，用名字是它的那一份（名字见 --list）
        #[arg(long, value_name = "快照名字", conflicts_with = "list")]
        snapshot: Option<String>,
        /// 只列出找到的快照，不恢复
        #[arg(long)]
        list: bool,
        /// 加密的快照要的主密钥，存成的文件；不给时用这台机器上的，没有时从标准输入读
        #[arg(long, value_name = "文件")]
        master_key_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum LocationCommand {
    /// 添加存储位置。添加之后是待启用：什么都不往那里放，可以先设标签，再用
    /// location set <名称> --desired enabled 启用
    Add {
        name: String,
        /// 添加完马上启用
        #[arg(long)]
        enable: bool,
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
    /// 启用（on）、停用（off）一个存储位置的加密，或者换一把新的密钥（renew）。之后写进去的马上用新的
    /// 方式，已有的由 serve 或 mount 在后台一份份重写，期间照常读写
    Encrypt {
        name: String,
        to: EncryptTo,
        /// 停用最后一个加密的存储位置时要加：之后放到各存储位置的元数据库快照也不加密
        #[arg(long)]
        yes: bool,
    },
    /// 列出存储位置
    List,
    /// 接入并检查每个存储位置的状态：在线与否、空间
    Status,
    /// 这个存储位置上还有多少副本、其中多少只有这一份（排空的进度，也是移除前的预览）
    Usage { name: String },
    /// 移除存储位置的记录（不动里面的文件）。默认要求已经排空，并且没有副本要求或备用存储位置
    /// 点名它；这里被隔离的副本不挡移除，它们的记录一并丢掉，文件留着（有几份先用 usage 查看）
    Remove {
        name: String,
        /// 即使这里还有副本、还被点名也移除：只在这里有副本的数据从此读不到，点名它的条目靠剩下的凑份数，凑不满就未达成
        #[arg(long)]
        force: bool,
        /// 只预览强制移除：哪些数据会读不到、要往别处补多少，不移除
        #[arg(long)]
        dry_run: bool,
    },
    /// 改名
    Rename { name: String, new_name: String },
    /// 取消排空：回到排空之前的期望状态（启用或只读）。已经搬走的数据不再搬回
    CancelDrain { name: String },
    /// 上线：重新接入并核对身份标记，一致才恢复使用。下线的回到下线之前的
    /// 期望状态（启用或只读）；意外离线的（判定离线，或启动时没接入）又能访问之后
    /// 过一会儿会自动恢复，不想等、或者用 set --auto-online off 关掉了自动恢复的，也这样上线
    Online { name: String },
    /// 测速：直接在这个存储位置上写、读一些临时数据，看大文件和小文件的读写大约有多快、适合放什么。
    /// 一般不到一分钟，测完删掉
    SpeedTest {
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
    /// 设置存储位置的标签（整体替换）、期望状态、保留空间、定期检查周期或意外离线后要不要自动恢复。
    /// 改标签、启用、排空之前先给出预览：要复制多少、从哪里到哪里，哪些搬不走
    Set {
        name: String,
        /// 标签，可重复，例如 --tag media=ssd；给出任何 --tag 或 --clear-tags 时整体替换
        #[arg(long = "tag", value_name = "键=值")]
        tags: Vec<String>,
        #[arg(long)]
        clear_tags: bool,
        /// enabled、read-only、offline 或 drained
        #[arg(long)]
        desired: Option<String>,
        /// 和 --desired drained 一起用：这次排空不用备用存储位置。保底份数需要、别处放不下的
        /// 副本留在这里，排空不会完成。不给时可以用；正在排空的再排空一次就改这一项
        #[arg(long, requires = "desired")]
        no_fallback: bool,
        /// 这个存储位置自己的保留空间：可用空间不高于它时不再往这里放新数据。写成大小（50GiB、
        /// 512MiB）、占总空间的比例（5%），或两者用逗号连起来（取较大者）；0 表示不保留
        #[arg(long, value_name = "大小或比例", conflicts_with = "inherit_reserve")]
        reserve: Option<String>,
        /// 去掉这个存储位置自己的保留空间，沿用文件系统级的设置（没有时用内置默认）
        #[arg(long)]
        inherit_reserve: bool,
        /// 这个存储位置自己的定期检查周期：天数（30d）、小时数（36h），或 off（不定期检查：
        /// 这里的冷数据坏了不会被发现）
        #[arg(long, value_name = "周期", conflicts_with = "inherit_check_every")]
        check_every: Option<String>,
        /// 去掉这个存储位置自己的定期检查周期，跟随文件系统级的设置
        #[arg(long)]
        inherit_check_every: bool,
        /// 只预览改标签、启用或排空，不改
        #[arg(long, conflicts_with_all = ["reserve", "inherit_reserve", "check_every", "inherit_check_every", "auto_online"])]
        dry_run: bool,
        /// 意外离线后自动恢复：on（默认）或 off。打开时，不是用户下线的存储位置离线之后，又能访问、
        /// 确认还是它自己，过一会儿就自动上线；关掉时等用户上线。用户下线的总是等用户上线
        #[arg(long, value_name = "on 或 off")]
        auto_online: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum BlobCommand {
    /// 创建 blob，打印它的 id
    Create,
    /// 列出 blob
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
    /// 概况：存储位置、策略、数据量，以及还有什么要处理
    Status,
    /// 后台任务：进行中的（进度、由谁发起）、定期任务下次什么时候做、最近结束的，以及上次检查。
    /// 后台任务只在 serve 或 mount 里进行，这条命令转给它来回答
    Tasks,
    /// 物理删除已到期的待删除 object。serve 或 mount 在运行时交给它作为后台任务执行。
    /// 删掉的文件、搬走的副本先留一段时间（宽限期）才到期，让正在读它们的程序读完
    Reclaim {
        /// 不等宽限期，把还没到期的也现在就删。只加它时先列出有多少，不删；加上 --yes 才删。
        /// 正在读它们的程序可能读到错误
        #[arg(long)]
        now: bool,
        /// 只把这个存储位置上的提前（配合 --now）
        #[arg(long, requires = "now")]
        location: Option<String>,
        /// 确认现在就删（配合 --now）
        #[arg(long, requires = "now")]
        yes: bool,
        /// 只提前到期不晚于这个时间（毫秒时间戳）的，也就是先列出来看过的那些：照抄列出时给的
        /// （配合 --yes）。不写就是执行时等着的全部
        #[arg(long, value_name = "时间", requires = "yes")]
        until: Option<u64>,
        #[command(flatten)]
        wait: NoWait,
    },
    /// 让每个 object 的副本符合策略：补缺的，满足后清多余的。serve 或 mount 在运行时交给它
    /// 作为后台任务执行（任务页里叫“重新规划”）
    Reconcile {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 逐个副本核对大小和校验和，找出丢失和损坏的副本，做完之后修复：隔离有问题的副本
    /// （这个 object 另有一份当下核对通过的副本时才隔离，缓存副本也算），恢复又通过核对的
    /// 被隔离的副本，然后调和。被隔离的副本不再算数，记录和文件留着，用 maintain quarantine
    /// 查看和删除。一个存储位置一次丢失大量副本时暂停对它的修复。serve 或 mount 在运行时
    /// 交给它作为后台任务执行
    Check {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 整理整个文件系统：达到触发条件的 tile 合并成互不重叠的完整 object（和刷出之后顺带做的
    /// 一样，只是看遍所有 tile）。压缩开着时，原来没有压缩、压得动的数据也压缩了重写，一天之内
    /// 改过的先不动。serve 或 mount 在运行时交给它作为后台任务执行
    Compact {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 重写副本：启用、停用加密或换了密钥之后，把以前写的副本换成现在的方式。serve 或 mount 运行时会
    /// 自己做，在运行时交给它作为后台任务执行
    Rewrite {
        #[command(flatten)]
        wait: NoWait,
    },
    /// 等待确认的副本：该移除、该淘汰，但别的副本所在的存储位置离线，确认不了那里的副本完好，要等它
    /// 上线的。按在等哪个存储位置列出份数、大小和涉及的文件；上线之后会自动确认并删除
    Waiting,
    /// 不等一个离线的存储位置上线，把等它的副本直接删掉：它上面的副本不经核对就算数，在线的副本照样
    /// 先读出来核对。默认只删到期的缓存副本。不带 --confirm 时只说明会删掉什么、删完之后多少文件只剩
    /// 那个存储位置上的副本，并给出确认码。那个存储位置已经坏了的，不要用它，应当强制移除
    /// （location remove --force）。serve 或 mount 在运行时交给它作为后台任务执行
    DropWaiting {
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
    /// 被隔离的副本：列出，确认后删除
    #[command(subcommand)]
    Quarantine(QuarantineCommand),
    /// 解除恢复保护，不等没查到的存储位置。元数据库从快照或备份恢复之后，整体检查查过全部存储位置
    /// 之前不删除任何 object 文件、不移除任何副本；有存储位置再也接不上时用它。不带 --yes 时只说明
    /// 后果，不解除
    LiftRecoveryHold {
        /// 确认解除
        #[arg(long)]
        yes: bool,
    },
    /// 照常修复一个暂停了自动修复的存储位置（它一次丢失了大量副本）：确认那些副本真的丢了之后用。
    /// 它上面暂缓修复的副本按修复的规则处理：重新读一遍，这个 object 另有一份当下通过的副本才隔离；
    /// 然后解除暂停，接着调和。路径或挂载出了问题的，应该先修好再重新检查
    ResumeRepair {
        /// 存储位置的名字
        #[arg(value_name = "存储位置")]
        location: String,
    },
}

/// 交给常驻进程的维护任务要不要等它做完。
#[derive(clap::Args, Clone, Copy)]
pub struct NoWait {
    /// 交给运行中的 serve 或 mount 之后立刻返回，不等它做完（进度和结果用 maintain tasks
    /// 或网页的任务页查看）。没有 serve 或 mount 在运行时不能用
    #[arg(long)]
    pub no_wait: bool,
}

#[derive(Subcommand)]
pub enum QuarantineCommand {
    /// 列出被隔离的副本：所在的存储位置、所属的文件、原因、占用，以及补齐了没有
    List,
    /// 删除被隔离的副本：损坏的副本的文件交给待删除，过了宽限期删掉；丢失的副本只删记录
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
    /// `daemon.rs` 的 `Service::run` 里执行。
    pub fn way(&self) -> Way {
        use crate::drivers_cmd::DriverCommand as V;
        use crate::policy_cmd::{BindingCommand as N, RequirementCommand as Q};
        use crate::rules_cmd::RuleCommand as R;
        use Way::*;
        use files::{FileCommand as F, TagCommand as T, XattrCommand as A};
        use {BlobCommand as B, FsCommand as S, KeyCommand as K, LocationCommand as L};
        use {MaintainCommand as M, MetadataCommand as D, MountsCommand as P};
        match self {
            Self::Fs(
                S::Create { .. }
                | S::Info
                | S::Name { .. }
                | S::Reserve { .. }
                | S::CheckEvery { .. }
                | S::Compression { .. }
                | S::ConfirmWindow { .. }
                | S::Policy { .. }
                | S::Requirement(Q::List | Q::Add { .. } | Q::Set { .. } | Q::Rm { .. })
                | S::Binding(N::List | N::Add { .. } | N::Set { .. } | N::Mv { .. } | N::Rm { .. }),
            ) => Here,
            Self::Driver(V::List | V::Enable { .. } | V::Disable { .. } | V::Test { .. }) => Here,
            Self::Serve { .. } => Here,
            // 没有常驻进程时，自己就是常驻进程：那时独占。
            Self::Mount { .. } => Daemon,
            // 没有常驻进程时报错；看和去掉自动挂载的记录除外，那是本机配置。
            Self::Umount { .. }
            | Self::Mounts {
                action: None | Some(P::Remount { .. } | P::Forget { .. } | P::Auto { .. }),
            } => Daemon,
            Self::Key(K::Status | K::Backup { .. } | K::Confirm) => Here,
            // 要用接入着的存储位置。
            Self::Key(K::Import { .. } | K::Change { .. }) => DaemonOrAlone,
            Self::Location(
                L::Add { .. }
                | L::List
                | L::Usage { .. }
                | L::Rename { .. }
                | L::CancelDrain { .. }
                | L::Set { dry_run: false, .. }
                | L::SpeedTest { last: true, .. },
            ) => Here,
            Self::Location(L::Remove { dry_run: false, .. }) => HereAlone,
            Self::Location(
                L::Status
                | L::Online { .. }
                | L::Set { dry_run: true, .. }
                | L::Remove { dry_run: true, .. },
            ) => Daemon,
            // 测速往存储位置里写临时数据。
            Self::Location(L::Encrypt { .. } | L::SpeedTest { last: false, .. }) => DaemonOrAlone,
            Self::Metadata(
                D::Path
                | D::Restore { .. }
                | D::Verify { .. }
                | D::SnapshotEvery { .. }
                | D::SnapshotKeep { .. }
                | D::Recover { .. },
            ) => Here,
            Self::Metadata(D::Backup { .. } | D::Snapshots) => Daemon,
            // 往存储位置里放快照、清理更早的。
            Self::Metadata(D::Snapshot { .. }) => DaemonOrAlone,
            // 解除恢复保护只改一个设置。
            Self::Maintain(M::LiftRecoveryHold { .. }) => Here,
            Self::Maintain(
                M::Status
                | M::Tasks
                | M::Waiting
                | M::DropWaiting { confirm: None, .. }
                | M::Reclaim {
                    now: true,
                    yes: false,
                    ..
                }
                | M::Quarantine(QuarantineCommand::List),
            ) => Daemon,
            Self::Maintain(
                M::DropWaiting { .. }
                | M::Reclaim { .. }
                | M::Reconcile { .. }
                | M::Check { .. }
                | M::Compact { .. }
                | M::Rewrite { .. }
                | M::Quarantine(QuarantineCommand::Delete { .. })
                | M::ResumeRepair { .. },
            ) => DaemonOrAlone,
            Self::Blob(B::List | B::Length { .. } | B::Read { .. }) => Daemon,
            Self::Blob(B::Create | B::Write { .. } | B::Truncate { .. } | B::Delete { .. }) => {
                DaemonOrAlone
            }
            // 测这台机器上的普通目录：和元数据库没有关系。
            Self::File(F::SpeedTest { mounted: true, .. }) => Here,
            Self::File(
                F::Ls { .. }
                | F::Stat { .. }
                | F::Cat { .. }
                | F::Xattr(A::Get { .. } | A::List { .. })
                | F::Tag(T::Ls { .. })
                | F::Rule(R::Ls | R::Show { .. } | R::Apply { dry_run: true, .. }),
            ) => Daemon,
            Self::File(
                F::Mkdir { .. }
                | F::Put { .. }
                | F::Rm { .. }
                | F::Rmdir { .. }
                | F::Mv { .. }
                | F::Ln { .. }
                | F::Chmod { .. }
                | F::Truncate { .. }
                | F::Xattr(A::Set { .. } | A::Rm { .. })
                | F::Tag(T::Set { .. } | T::Rm { .. })
                | F::SpeedTest { mounted: false, .. }
                | F::Rule(
                    R::Set { .. }
                    | R::Rm { .. }
                    | R::Attach { .. }
                    | R::Apply { dry_run: false, .. },
                ),
            ) => DaemonOrAlone,
        }
    }
}

pub type Failure = String;

fn parse_owner(s: &str) -> Result<(u32, u32), String> {
    let num = |t: &str| t.parse::<u32>().map_err(|_| format!("“{t}”不是数字"));
    match s.split_once(':') {
        Some((u, g)) => Ok((num(u)?, num(g)?)),
        None => {
            let u = num(s)?;
            Ok((u, u))
        }
    }
}
