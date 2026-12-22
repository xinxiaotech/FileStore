import type { ReactNode } from 'react'
import { date, dateTime } from '../format'
import { daemonNoWebdav, filesystem } from '../fixtures/shell'
import { NOW, cloud, fresh, healthy, mixed, none, oldDisk, oldDiskDrained, oldDiskHeld, oldDiskNamed, oldDiskUnplaced, oldDiskWaiting, readOnly, seagate, ssd, ssdFallback, wd8t, withFallback } from '../fixtures/locations'
import { computing, drainNamed, drainNoFallback, drainOffline, drainPartly, drainWithFallback, enableCannotWrite, enableCopies, enableManyRoutes, failed, previewNothing, queued, ready, removeLosing, removeOthers, removeSafe, removeSettingsUnreadable, removeUnreadable, removeWorse, stopped, tagsMove, tagsShort } from '../fixtures/locationPreview'
import { overviewBackFailed, overviewBusy, overviewCalm, overviewFresh, overviewReachable } from '../fixtures/overview'
import { applyNothing, applyRecordings } from '../fixtures/applyRules'
import { draftFsNamed, requirementNamesRemoved, requirementNamesRemovedDraining, requirementNamesRemovedMet, draftConflict, draftFs, draftRecording, draftRecordingOffsite, draftWriteCache, draftZeroNoCache, manyOrphans, newFileRules, pendingDelete, pendingMove, preview, previewConflict, previewNoSpace, replicaRequirements, requirementPreview, writeCacheNotes, zeroNoCacheNotes } from '../fixtures/policy'
import { mountsData, mountsEmpty, mountsForbidden, mountsConfigError, mountsForeground, mountsMac, mountsPickerError, mountsPickerNotEmpty, mountsUnsupported, mountsWindows } from '../fixtures/mounts'
import { settingsData, settingsRemote, settingsUnnamed, snapshotCancelled, snapshotInfo, snapshotNewerThere, snapshotNoLocation, snapshotOffFailed } from '../fixtures/settings'
import { NewMountDirDialog, UnmountDialog } from '../views/MountsView'
import { WebdavHelpDialog, FsNameDialog, BackupDialog, StopDialog, SnapshotSettingsDialog } from '../views/SettingsView'
import { periodicOff, periodicRunning, tasksBoosted, tasksBusy, tasksChecking, tasksIdle, tasksPausedLimited, tasksQueued, tasksLoss, tasksNeverChecked, tasksPaused, tasksPausedCorruptOnly, tasksRecovered, tasksRecoveredWaiting, tasksBackend, tasksBackendQuarantined } from '../fixtures/tasks'
import { CheckEveryDialog, EditLocationTagsDialog, RenameLocationDialog, ForceRemoveDialog, AddLocationDialog, NameTagsDialog, DrainDialog, EnablePreviewDialog, NeedsActionDialog, OnlineRejectedDialog, RemoveDialog, ReserveDialog, TakeOfflineDialog } from '../views/LocationDialogs'
import { ApplyRulesStory, CreateStory, FileDetailStory, FileVerifyStory, FilesStory, FilesSummaryStory, LocationsStory, MountsStory, MoveStory, OverviewStory, PolicyStory, SettingsStory, ShellStory, TasksStory } from './stories'
import { deleteDir, deleteEmptyDir, deleteFile, downloadOffline, uploadConflicts, uploadsBusy, uploadsDone } from '../fixtures/fileOps'
import { DeleteDialog, DownloadFailedDialog, MkdirDialog, RenameDialog, UploadConflictDialog } from '../views/FileDialogs'
import { NotImplementedHost, notImplemented } from '../components/notImplemented'
import { NotImplementedDialog } from '../views/NotImplementedDialog'
import { ServerDirDialog } from '../views/ServerDirDialog'
import { summarize } from '../model/tasks'
import { DeleteQuarantinedDialog, LiftRecoveryHoldDialog, PeriodicCheckDialog, ShortenGraceDialog, TaskLimitDialog } from '../views/TasksView'
import { EditFileTagsDialog, NewFileRulesDialog, ReattachRulesDialog } from '../views/FileTagDialogs'
import { detailOk, namesRemovedEntries } from '../fixtures/files'
import { InfoTip } from '../views/parts'
import { photos2024 } from '../fixtures/files'
import { photoBlobs, quarantinedBlob, videoBlobs, videoEntries } from '../fixtures/structure'
import { verifyOf, type Scenario } from '../fixtures/verify'

/**
 * 界面展示：把各个视图在各种状态下摆出来看。
 * 这里只有视图和示意数据，不取数据；点按钮只在页面底部记一行“触发了什么”。
 * 开发时 `npm run dev`，打开 /showcase.html。不进正式构建。
 */

interface Story { id: string; group: string; title: string; desc: string; el: ReactNode; bare?: boolean }

const noop = () => {}
const GiB = 1024 ** 3
/** WD-8T 上的唯一副本：下线前的检查列出的。 */
const wd8tOnly = [{ what: '/照片/2024/原片/…', fileCount: 611, bytes: 4.17 * GiB }, { what: '/照片/2024/IMG_2043.CR3', fileCount: 1, bytes: 30.2 * 1024 ** 2 }]

/** 还没有排空的旧盘，和排空对话框里的几个操作。 */
const drainable = { ...oldDisk, desired: 'enabled' as const }
const drainOps = { onFallback: noop, onOpenPolicy: noop, onCancel: noop, onConfirm: noop, onAgain: noop, onStop: noop }

const pano = photoBlobs['全景.jpg']
const wedding = videoBlobs['婚礼-4K.mov']
/** 全景.jpg 第一个 tile 里第 2 个 object 的一份损坏（会自动修复）；第二个 tile 里：第 3 个 object 的一份损坏、第 8 个的一份丢失（都有另一份好的，会自动修复）；第 14 个两份都坏（无法修复）。 */
const panoFaults: Scenario['faults'] = (t, o, r) => (t === 0 ? (o === 2 && r === 0 ? 'corrupt' : undefined) : t !== 1 ? undefined : o === 3 && r === 0 ? 'corrupt' : o === 8 && r === 1 ? 'missing' : o === 14 ? (r === 0 ? 'corrupt' : 'missing') : undefined)
const vIdle = verifyOf(pano, { phase: 'idle' })
const vRunning = verifyOf(wedding, { phase: 'running', progress: 0.42, allOnline: true, faults: (t, o, r) => (t === 50 && o === 2 && r === 0 ? 'corrupt' : undefined) })
const vRunningOffline = verifyOf(pano, { phase: 'running', progress: 0.6 })
const vCancelled = verifyOf(wedding, { phase: 'cancelled', progress: 0.3, allOnline: true })
const vOk = verifyOf(pano, { phase: 'done', allOnline: true })
const vUnreachable = verifyOf(pano, { phase: 'done' })
const vProblems = verifyOf(pano, { phase: 'done', allOnline: true, faults: panoFaults })
const vProblemsPaused = verifyOf(pano, { phase: 'done', allOnline: true, faults: panoFaults, paused: true })

/** 提示部件：收起、展开（靠左、靠右对齐）、较长的说明。 */
function InfoTipShowcase() {
  return (
    <div className="fs" style={{ padding: '20px 20px 150px', display: 'flex', flexDirection: 'column', gap: 36 }}>
      <div>收起：词的旁边有一个小“i”，点它、聚焦后回车、触屏点按都能展开。 <span className="chip warn"><i aria-hidden="true" />接入不上 17</span><InfoTip label="接入不上">所在的存储位置暂时读不到。</InfoTip></div>
      <div>展开，说明框靠左：<InfoTip label="待整理" defaultOpen>这一格的 slice 太多，或被后来的写入遮住的部分太多，整理之后读起来更快、占的空间更少。</InfoTip></div>
      <div style={{ textAlign: 'right' }}>展开，靠右（用在靠近右边缘的地方）：<InfoTip label="接入不上" align="right" defaultOpen>这份副本所在的存储位置暂时读不到：离线、需要登录，或读取时出了错。没读到内容，就没法判断副本有没有问题，所以既不算无误，也不算有问题。让存储位置恢复后再核对。</InfoTip></div>
    </div>
  )
}

const stories: Story[] = [
  { id: 'create', group: '首次使用', title: '创建文件系统', desc: '元数据库还不存在时只提供这一页。所有者留空就是运行服务的用户。', el: <CreateStory />, bare: true },
  { id: 'create-error', group: '首次使用', title: '创建失败', desc: '服务端给的原因显示在按钮上方，表单留着，改了可以再试。', el: <CreateStory owner="user" error="创建失败：所有者要写成 UID 或 UID:GID，都是数字" />, bare: true },
  { id: 'create-busy', group: '首次使用', title: '创建好了，等服务换成正常的界面', desc: '创建和等待期间表单不能改，按钮不能再点；服务换好后页面自己刷新。', el: <CreateStory owner="1000:1000" busy="starting" />, bare: true },
  { id: 'create-fixed-path', group: '首次使用', title: '不能改元数据库路径', desc: '服务没有监听在本机地址时，路径只显示、不能改，说明怎么换。', el: <CreateStory pathEditable={false} />, bare: true },
  { id: 'ov-fresh', group: '概览', title: '刚创建', desc: '只有一个存储位置，提示文件只有一份副本。', el: <OverviewStory data={overviewFresh} daemon={daemonNoWebdav} /> },
  { id: 'ov-reachable', group: '概览', title: '离线的盘接回来了', desc: '又能访问了，过一会儿自动恢复：说约多久，不用做什么；按钮直接到这个存储位置，不想等可以上线。', el: <OverviewStory data={overviewReachable} /> },
  { id: 'ov-back-failed', group: '概览', title: '接回来了，自动恢复没有成功', desc: '又能访问了，但接入不了（例如接回来的盘成了只读）：说原因和约多久后再试，不说“不用做什么”。', el: <OverviewStory data={overviewBackFailed} /> },
  { id: 'ov-calm', group: '概览', title: '一切正常', desc: '快速开始已收起，没有待处理的事。', el: <OverviewStory data={overviewCalm} /> },
  { id: 'ov-busy', group: '概览', title: '有需要处理的事', desc: '离线、登录过期、触到保留空间、一个存储位置暂停了自动修复、检查发现损坏（已自动隔离）、副本要求还点名着已经移除的存储位置。快速开始的几步都做完了，已收起。', el: <OverviewStory data={overviewBusy} badges={{ locations: 3, policy: 1, tasks: 2 }} /> },
  { id: 'files-plain', group: '文件', title: '没有选中、没有离线数据', desc: '只看列表。', el: <FilesStory entries={photos2024.filter((e) => e.health.state === 'ok')} offline={false} path={['照片', '2024']} /> },
  { id: 'files-detail', group: '文件', title: '选中一个文件', desc: '放置状态、副本所在的存储位置、策略来源；目录里有离线数据时顶部有提示。', el: <FilesStory entries={photos2024} selected="IMG_2041.CR3" path={['照片', '2024']} /> },
  { id: 'files-fallback', group: '文件', title: '选中一个有备用副本的文件', desc: '设置了备用存储位置 media=ssd：外置盘 WD-8T 离线时写入，第二份临时放在内置 SSD 上。副本列表里标“备用”，保底份数下面说明为什么、什么时候淘汰。', el: <FilesStory entries={photos2024} selected="IMG_2045.CR3" path={['照片', '2024']} /> },
  { id: 'files-names-removed', group: '文件', title: '已达成，但还点名着已移除的存储位置', desc: '条目只要一份、点名的两个里有一个被强制移除了：剩下的那个上有，份数够就是已达成；另外提示到放置策略页去掉或换掉它。', el: <FilesStory entries={namesRemovedEntries} selected="扫描件.pdf" offline={false} path={['照片', '2024']} /> },
  { id: 'files-dir', group: '文件', title: '选中一个目录', desc: '目录可以打开、改名、移动、删除，也从这里进入它的新文件规则。', el: <FilesStory entries={photos2024} selected="春节" offline={false} path={['照片', '2024']} /> },
  { id: 'files-summary', group: '文件', title: '边栏摘要和“查看完整详情”入口', desc: '存储结构不放在边栏里，边栏只留摘要和一个进入完整详情页的链接。', el: <FilesSummaryStory entries={videoEntries} blob={videoBlobs['婚礼-4K.mov']} /> },
  { id: 'files-empty', group: '文件', title: '空目录', desc: '', el: <FilesStory entries={[]} offline={false} path={['照片', '2025']} /> },
  { id: 'files-load-failed', group: '文件', title: '读取目录失败', desc: '例如刷新时这个目录已经被删掉。路径和页头照常显示，可以从路径走到上级目录；读取中也是在同一个地方显示。', el: <FilesStory entries={[]} offline={false} path={['照片', '2022']} failed="/照片/2022：不存在" /> },
  { id: 'files-uploading', group: '文件', title: '上传中', desc: '上传队列在页头下面：每个文件的进度；同名的先停下，等用户选覆盖还是跳过；失败的写明原因（这里是凑不够保底份数），可以重试。切到别的页面照常上传，关掉网页会中断。', el: <FilesStory entries={photos2024} path={['照片', '2024']} uploads={uploadsBusy} /> },
  { id: 'files-upload-done', group: '文件', title: '上传结束，有一个失败', desc: '全部结束后可以清除列表；失败的说明没有改动任何文件。', el: <FilesStory entries={photos2024} offline={false} path={['照片', '2024']} uploads={uploadsDone} /> },
  { id: 'dlg-file-tags', group: '文件 · 对话框', title: '编辑文件标签', desc: '规则打的标签旁边有“规则”，其余的不标；删掉规则打的标签试试，会提示规则不会自己再打上。', bare: true, el: <EditFileTagsDialog name={detailOk.name} fileTags={detailOk.fileTags} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-newfile-rules', group: '文件 · 对话框', title: '目录的新文件规则', desc: '按扩展名自动加标签。保存不改动已有的文件；要按新规则重算，用“保存并对已有文件应用…”，进入确认页查看和挑选。', bare: true, el: <NewFileRulesDialog rules={newFileRules[0]} taggedFiles={6510} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-upload-conflict', group: '文件 · 对话框', title: '上传时同名文件已存在', desc: '逐个勾选要覆盖的，其余跳过；默认一个都不勾。覆盖找不回原来的内容。', bare: true, el: <UploadConflictDialog dir="/照片/2024" conflicts={uploadConflicts} onSkipAll={noop} onOverwrite={noop} /> },
  { id: 'dlg-delete-file', group: '文件 · 对话框', title: '删除文件', desc: '没有回收站，说清楚找不回来。', bare: true, el: <DeleteDialog t={deleteFile} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-delete-dir', group: '文件 · 对话框', title: '删除非空目录', desc: '列出里面有多少；要输入目录名才能删。里面有数据在离线存储位置上的，说明数据等它上线后才清理。', bare: true, el: <DeleteDialog t={deleteDir} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-delete-empty', group: '文件 · 对话框', title: '删除空目录', desc: '空目录不用输入目录名。', bare: true, el: <DeleteDialog t={deleteEmptyDir} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-newfile-rules-new', group: '文件 · 对话框', title: '目录的新文件规则：还没有设，保存没成', desc: '目录还没有自己的规则时先给一条空的；把各条都删掉再保存就是去掉这个目录的规则。保存没成时在对话框里说明原因，改了再存。', bare: true, el: <NewFileRulesDialog rules={{ id: '', dir: '/下载', rules: [{ extensions: 'a.b', fileTags: [], fileCount: 0 }] }} taggedFiles={0} error="保存失败：扩展名里不能有点、斜杠、等号、冒号和控制字符：a.b（只比较文件名最后一个点之后的部分）" onCancel={noop} onSave={noop} /> },
  { id: 'dlg-mkdir', group: '文件 · 对话框', title: '新建目录', desc: '名字为空、含 /、和已有的重名时不能新建，提示原因。上级目录有新文件规则时说明新目录里也按它打标签。', bare: true, el: <MkdirDialog parent="/录播/2025" siblings={['2025-01 直播 01.flv']} rulesFrom="/录播" onCancel={noop} onCreate={noop} /> },
  { id: 'dlg-rename-file', group: '文件 · 对话框', title: '改名文件', desc: '没改、为空或和同目录里的重名时不能保存。说明改名不搬数据、不改标签。', bare: true, el: <RenameDialog name="IMG_2041.CR3" kind="file" siblings={photos2024.map((e) => e.name)} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-move', group: '文件 · 对话框', title: '移动', desc: '逐层选目标目录（可以点“打开”和“上一级”试试）。还在原来的目录时不能移；说明移动不搬数据、不改标签，目标目录的新文件规则不管移进来的。', bare: true, el: <MoveStory from="/照片/2024/IMG_2041.CR3" kind="file" start={['照片', '2024']} /> },
  { id: 'dlg-move-conflict', group: '文件 · 对话框', title: '移动：目标目录里有同名的', desc: '不覆盖，提示先改名。', bare: true, el: <MoveStory from="/照片/2024/IMG_2041.CR3" kind="file" start={['照片', '2023']} conflict /> },
  { id: 'dlg-download-failed', group: '文件 · 对话框', title: '下载不了', desc: '下载前先检查读不读得到；读不到时说明原因、给出去存储位置的入口，而不是让浏览器存下一个错误页。', bare: true, el: <DownloadFailedDialog x={downloadOffline} onClose={noop} onGoLocations={noop} /> },
  { id: 'fd-small', group: '文件详情页', title: '小文件', desc: '左边基本信息，右边存储结构。1 个 tile；点格子看 slice，点 slice 看 object。', el: <FileDetailStory blob={photoBlobs['IMG_2044.CR3']} /> },
  { id: 'fd-pano', group: '文件详情页', title: '待整理，且一部分 object 在离线的盘上', desc: '第 2 个 tile 同时是“待整理”和“部分可读”：格子右上角橙色，填充一半蓝一半红；slice 里红色的条是副本都离线的。', el: <FileDetailStory blob={photoBlobs['全景.jpg']} firstTile={1} /> },
  { id: 'fd-video', group: '文件详情页', title: '大文件：640 个 tile 一格一个', desc: '预选的是第 480 格：待整理而且全部不可读。其余各段：96–110 待整理；300–329 不可读；560–579 部分可读；末尾没写过。', el: <FileDetailStory blob={videoBlobs['婚礼-4K.mov']} firstTile={480} /> },
  { id: 'fd-quarantined', group: '文件详情页', title: '有被隔离的副本', desc: '选中的 object 在网盘上有一份被隔离的副本（检查时发现损坏）：列在算数的副本后面，标“已隔离”和原因、隔离了多久；它不算数，读取不用，在任务页确认后删除。', el: <FileDetailStory blob={quarantinedBlob} /> },
  { id: 'fd-vm', group: '文件详情页', title: '稀疏的大文件', desc: '虚拟机磁盘，大半没写过（虚线空框）。', el: <FileDetailStory blob={videoBlobs['win10.qcow2']} /> },
  { id: 'fd-huge', group: '文件详情页', title: '超大文件：1 TiB，16384 个 tile', desc: '超过一屏能铺开的上限，一格代表一组 tile；点一组再展开。', el: <FileDetailStory blob={videoBlobs['备份-2023.img']} /> },
  { id: 'fv-idle', group: '文件核对', title: '还没开始', desc: '先说明要读出多少份副本、多少字节（有副本在网络上的存储位置时还会提示产生流量，这个文件没有）。没有开始时不提供“核对状态”着色（这时没有“本次”的状态），格子按“能不能读”着色；核对开始后出现切换，并自动切到“核对状态”。', el: <FileVerifyStory blob={pano} v={vIdle} /> },
  { id: 'fv-running', group: '文件核对', title: '核对中（大文件）', desc: '40 GiB、640 个 tile，进度 42%：已核对的格子是绿色（无误），斜纹是正在核对的，灰色是等待核对的，红点是已经发现有问题的。可以取消，已得到的结果保留。', el: <FileVerifyStory blob={wedding} v={vRunning} /> },
  { id: 'fv-running-offline', group: '文件核对', title: '核对中，有存储位置离线', desc: '离线的外置盘上的副本读不到，格子标成“接入不上”（黄色斜纹），不下结论。', el: <FileVerifyStory blob={pano} v={vRunningOffline} firstTile={1} /> },
  { id: 'fv-cancelled', group: '文件核对', title: '已取消', desc: '已核对的结果保留，本次未核对的格子保持灰色；可以重新核对。', el: <FileVerifyStory blob={wedding} v={vCancelled} /> },
  { id: 'fv-ok', group: '文件核对', title: '核对完成，全部无误', desc: '', el: <FileVerifyStory blob={pano} v={vOk} /> },
  { id: 'fv-unreachable', group: '文件核对', title: '核对完成，一部分接入不上', desc: '能核对的都无误，离线的外置盘上的副本没有核对。', el: <FileVerifyStory blob={pano} v={vUnreachable} firstTile={1} /> },
  { id: 'fv-problems', group: '文件核对', title: '核对完成，发现问题', desc: '核对完自动修复：另有完好副本的，有问题的副本被隔离，格子变成空心框（等待补齐）；第一个 tile 只有能修的问题，是空心框。没有另一份完好副本的 object 只能报告，数据要从备份找回；第二个 tile 里有一个这样的 object，保持红色。', el: <FileVerifyStory blob={pano} v={vProblems} /> },
  { id: 'fv-problems-paused', group: '文件核对', title: '核对完成，有存储位置暂停了自动修复', desc: '和上一个是同样的问题，但丢失的副本所在的存储位置一次丢失了大量副本，暂停了自动修复：丢失的那份不隔离，格子保持红色，标“暂停了自动修复，没有隔离”，并说明到任务页处理；损坏的照常隔离。两份都有问题的 object 里丢失的那份不下结论，算“暂时无法修复”，不报告丢失。', el: <FileVerifyStory blob={pano} v={vProblemsPaused} /> },
  { id: 'loc-mixed', group: '存储位置', title: '各种状态都有', desc: '离线、需要处理、排空中、待启用、触到保留空间；选中的是离线的盘。', el: <LocationsStory locations={mixed} first={wd8t.id} /> },
  { id: 'loc-offline-reachable', group: '存储位置', title: '意外离线后又能访问了', desc: '系统探测时读到了它自己的身份标记：观察状态仍是离线，旁边写着约多久后自动恢复，详情里说明不想等就点“上线”。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, autoBack: { waitMs: 10_000, inMs: 8000 } } : l))} first={wd8t.id} /> },
  { id: 'loc-back-failed', group: '存储位置', title: '自动恢复没有成功', desc: '又能访问了，但接入不了：旁边和详情里说明上次为什么没有成功、约多久后再试。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, notAttached: 'failed', autoBack: { waitMs: 40_000, inMs: 35_000, failed: '存储位置是只读的' }, since: undefined, lastError: '存储位置是只读的', lastErrorAt: undefined } : l))} first={wd8t.id} /> },
  { id: 'loc-back-failed-gone', group: '存储位置', title: '自动恢复没有成功，又访问不到了', desc: '仍然说上次为什么没有成功，和能访问之后多久再试。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, notAttached: 'failed', autoBack: { waitMs: 40_000, inMs: null, failed: '存储位置是只读的' }, since: undefined, lastError: '存储位置是只读的', lastErrorAt: undefined } : l))} first={wd8t.id} /> },
  { id: 'loc-back-stuck', group: '存储位置', title: '自动接入一直没有回应', desc: '接入卡在没有回应的盘或网络里：说还没有回应、检查连接，不一直说马上恢复。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, notAttached: 'failed', autoBack: { waitMs: 10_000, inMs: 0, stuck: true }, since: undefined, lastErrorAt: undefined } : l))} first={wd8t.id} /> },
  { id: 'loc-offline-flapping', group: '存储位置', title: '接连离线了几次，要多等一会儿', desc: '刚恢复不久又离线的（接触不良、网络抖动），要能访问得更久才自动恢复：说明这回要多久。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, autoBack: { waitMs: 160_000, inMs: null } } : l))} first={wd8t.id} /> },
  { id: 'loc-offline-manual', group: '存储位置', title: '关了自动恢复，又能访问了', desc: '关掉了意外离线后自动恢复：旁边写着等你上线，详情里说明点“上线”恢复使用；设置那里写明是关。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, autoOnline: false, autoBack: undefined } : l))} first={wd8t.id} /> },
  { id: 'loc-confirming', group: '存储位置', title: '正在确认是不是离线了', desc: '接连访问不到，正在读身份标记确认，要几秒钟：这期间不读写它，不说离线，也不用上线。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, observed: 'confirming', since: undefined } : l))} first={wd8t.id} /> },
  { id: 'loc-offline-read-only', group: '存储位置', title: '只读的意外离线了', desc: '先说它离线了、怎样恢复，再说恢复之后仍然是只读；不说“已有数据照常可读”。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, desired: 'read-only' } : l))} first={wd8t.id} /> },
  { id: 'loc-offline-draining', group: '存储位置', title: '排空中的意外离线了', desc: '先说它离线了、怎样恢复，再说只有这里有的数据要等它恢复之后才搬得走。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? { ...l, observed: 'offline', autoBack: wd8t.autoBack, since: wd8t.since, free: null, tasks: [], lastError: wd8t.lastError, lastErrorAt: wd8t.lastErrorAt } : l))} first={oldDisk.id} /> },
  { id: 'loc-not-attached', group: '存储位置', title: '没有接入，也没有出错', desc: '下线之后只把期望状态改回了启用（例如用命令行）：没有东西丢失，不说“意外离线”，说明点“上线”开始使用。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, notAttached: 'never-tried', autoBack: undefined, since: undefined, lastError: null, lastErrorAt: undefined } : l))} first={wd8t.id} /> },
  { id: 'loc-attach-failed', group: '存储位置', title: '没有接入成功', desc: '启动时或上次上线时没有接入成功：指到最近的错误，说明接回之后会自动恢复。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, notAttached: 'failed', since: undefined, lastError: '没有身份标记，可能没有挂载', lastErrorAt: undefined } : l))} first={wd8t.id} /> },
  { id: 'loc-taken-offline', group: '存储位置', title: '下线（之前是只读）', desc: '用户自己下线的：说明怎样上线，上线后回到下线之前的只读。', el: <LocationsStory locations={mixed.map((l) => (l.id === seagate.id ? { ...l, desired: 'offline', observed: 'offline', resumeDesired: 'read-only', free: null } : l))} first={seagate.id} /> },
  { id: 'loc-reserve-share-unknown', group: '存储位置', title: '按比例保留、总空间不知道', desc: '离线的盘自己设了“总空间的 5%”：总空间不知道，比例暂按 0 算，照实说，不写成“不保留”。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, total: null, free: null, reserve: null, reserveFrom: 'location', reserveSetting: { size: { value: null, unit: 'GiB' }, percent: 5 }, reserveShareUnknown: true } : l))} first={wd8t.id} /> },
  { id: 'loc-draining', group: '存储位置', title: '排空中', desc: '有进度；可以取消排空。', el: <LocationsStory locations={mixed} first={oldDisk.id} /> },
  { id: 'loc-draining-held', group: '存储位置', title: '排空中（没有允许用备用存储位置）', desc: '排空时没勾“放到备用存储位置”：能搬的都搬走了，保底份数需要、别处放不下的 2,140 份留在这里，进度下面说明原因和怎样让排空完成。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskHeld : l))} first={oldDisk.id} /> },
  { id: 'loc-draining-unplaced', group: '存储位置', title: '排空中（预期位置放不下）', desc: '要放到 Seagate 以外的机械硬盘，现在只有离线的 WD-8T：能搬的都搬走了，剩下的 1,870 份留在这里，保底份数不缺它们，不放到备用存储位置；进度下面说明原因和怎样让排空接着进行。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskUnplaced : l))} first={oldDisk.id} /> },
  { id: 'loc-draining-named', group: '存储位置', title: '排空中（设置点名了它）', desc: '第 3 条绑定的预期位置只点名了这块盘：剩下的副本没有别的地方可放，说明是哪个设置、改掉它排空才能完成，有去放置策略页的按钮，不让人以为只能强制移除。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskNamed : l))} first={oldDisk.id} /> },
  { id: 'loc-draining-waiting', group: '存储位置', title: '排空中（等别的存储位置上线）', desc: '别处的份数够了，但其中一份在离线的 WD-8T 上：它上线之前这里的 1,870 份先留着，进度里说在等哪个存储位置。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskWaiting : l))} first={oldDisk.id} /> },
  { id: 'loc-drained', group: '存储位置', title: '排空完成', desc: '这里没有副本了：移除成为主要操作。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskDrained : l))} first={oldDisk.id} /> },
  { id: 'loc-drained-named', group: '存储位置', title: '排空完成（还被点名）', desc: '这里没有副本了，但还有设置点名它，不能普通移除：先说要改掉哪些。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? { ...oldDiskDrained, namedBy: oldDiskNamed.namedBy } : l))} first={oldDisk.id} /> },
  { id: 'loc-fallback', group: '存储位置', title: '上面有备用副本', desc: '设置了备用存储位置 media=ssd，外置盘 WD-8T 离线这 3 天写入的第二份临时放在内置 SSD 上：详情里写出份数和大小，预期位置补上之后淘汰。没有备用副本的存储位置不显示这一项。', el: <LocationsStory locations={withFallback} first={ssdFallback.id} /> },
  { id: 'loc-cloud', group: '存储位置', title: '需要处理（网盘登录过期）', desc: '网盘自己把定期检查设成了每 90 天（读要花流量）。', el: <LocationsStory locations={mixed} first={cloud.id} /> },
  { id: 'loc-check-off', group: '存储位置', title: '不定期检查', desc: '外置盘 Seagate-4T 自己设成不定期检查：详情里写明这里的冷数据坏了不会被发现。', el: <LocationsStory locations={mixed.map((l) => (l.id === seagate.id ? { ...l, checkEvery: 'off', checkEveryFrom: 'location', checkEverySetting: 'off' } : l))} first={seagate.id} /> },
  { id: 'loc-counted-ago', group: '存储位置', title: '份数和大小是几分钟前数的', desc: '副本很多时不是每次都重新数；旧得超过一分钟就说出来，不当成现在的。', el: <LocationsStory locations={healthy.map((l) => ({ ...l, countedAt: NOW - 3 * 60_000 }))} first={healthy[1].id} badges={{}} /> },
  { id: 'loc-healthy', group: '存储位置', title: '全部正常', desc: '没有任何需要处理的事。', el: <LocationsStory locations={healthy} first={healthy[1].id} badges={{}} /> },
  { id: 'loc-readonly', group: '存储位置', title: '只读与降级', desc: '期望只读、设备本身只读、访问变慢。', el: <LocationsStory locations={readOnly} first={readOnly[2].id} /> },
  { id: 'loc-empty', group: '存储位置', title: '还没有任何存储位置', desc: '刚创建的文件系统。', el: <LocationsStory locations={none} badges={{}} daemon={daemonNoWebdav} /> },
  { id: 'dlg-add', group: '存储位置 · 对话框', title: '添加存储位置', desc: '', bare: true, el: <AddLocationDialog drivers={[{ value: 'local', label: '本地目录' }, { value: 'cloud', label: '网盘' }, { value: 'object', label: '对象存储' }]} initialDir="/mnt/new-disk" systemDisk onCancel={noop} onNext={noop} onBrowse={noop} /> },
  { id: 'dlg-pick-dir', group: '存储位置 · 对话框', title: '添加存储位置：选目录', desc: '点“浏览…”后由服务端列出运行服务的那台机器上的目录：点目录名进入，选的是当前所在的目录；可以顺手新建一个。', bare: true, el: <ServerDirDialog title="选择存储位置的目录" host="nas" path="/mnt" dirs={['new-disk', 'seagate4t', 'wd8t']} canUp onUp={noop} onOpen={noop} onHome={noop} onMkdir={noop} onChoose={noop} onCancel={noop} /> },
  { id: 'dlg-pick-dir-failed', group: '存储位置 · 对话框', title: '添加存储位置：目录列不出来', desc: '写明服务端给的原因，可以回到默认目录；也可以取消后自己填路径。', bare: true, el: <ServerDirDialog title="选择存储位置的目录" host="nas" path="/mnt/new-disk" error="/mnt/new-disk：权限不够" canUp={false} onUp={noop} onOpen={noop} onHome={noop} onMkdir={noop} onChoose={noop} onCancel={noop} /> },
  { id: 'dlg-add-tags', group: '存储位置 · 对话框', title: '添加存储位置：名称与标签', desc: '标签全由用户填；用例子说明 disk 和 media 两个常用的键。添加之后是待启用，再看启用会复制什么。', bare: true, el: <NameTagsDialog suggestedName="新盘" suggestedTags={[]} onCancel={noop} onBack={noop} onNext={noop} /> },
  { id: 'dlg-add-tags-first', group: '存储位置 · 对话框', title: '添加存储位置：名称与标签（文件系统里还没有数据）', desc: '没有什么可预览的，添加和启用一步做完。', bare: true, el: <NameTagsDialog suggestedName="新盘" suggestedTags={[]} firstData onCancel={noop} onBack={noop} onNext={noop} /> },
  { id: 'dlg-enable', group: '存储位置 · 对话框', title: '添加存储位置：启用前预览', desc: '这时已经添加好了；说清启用会往这里复制多少，也可以以后再启用。', bare: true, el: <EnablePreviewDialog name={fresh.name} adding preview={ready(enableCopies)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-enable-nothing', group: '存储位置 · 对话框', title: '启用：没有要复制的', desc: '从详情里启用以前添加的：一句话，一个按钮。刚添加的没有要复制的就直接启用，不到这里。', bare: true, el: <EnablePreviewDialog name={fresh.name} preview={ready(previewNothing)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-enable-computing', group: '存储位置 · 对话框', title: '添加存储位置：正在算', desc: '副本很多时要算几秒：没有要复制的，算完就直接启用；有的话留在这里问。', bare: true, el: <EnablePreviewDialog name={fresh.name} adding auto preview={computing} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-enable-tags-failed', group: '存储位置 · 对话框', title: '添加存储位置：标签没有设上', desc: '预览是按没有标签算的，建议先不启用。', bare: true, el: <EnablePreviewDialog name={fresh.name} adding warning="标签没有设上：元数据库正忙。最好先不启用，在它的详情里重新编辑标签。" preview={ready(previewNothing)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-enable-later', group: '存储位置 · 对话框', title: '启用（待启用的存储位置）', desc: '从详情里点“启用”。来源很多时只列最大的几条。', bare: true, el: <EnablePreviewDialog name={fresh.name} preview={ready(enableManyRoutes)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-enable-cannot-write', group: '存储位置 · 对话框', title: '启用：现在还放不了新副本', desc: '说明原因，仍可以启用。', bare: true, el: <EnablePreviewDialog name={fresh.name} preview={ready(enableCannotWrite)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-enable-failed', group: '存储位置 · 对话框', title: '启用：没算出来、也没启用成', desc: '两件事分开说。', bare: true, el: <EnablePreviewDialog name={fresh.name} error="连不上常驻进程" preview={failed} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-rename', group: '存储位置 · 对话框', title: '存储位置改名', desc: '没改或为空时不能保存。', bare: true, el: <RenameLocationDialog l={wd8t} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-rename-failed', group: '存储位置 · 对话框', title: '存储位置改名：没有成功', desc: '保存失败时对话框不关，原因写在里面，填的东西还在；添加存储位置和编辑标签也一样。', bare: true, el: <RenameLocationDialog l={wd8t} error={`已有名为“${seagate.name}”的存储位置，换一个名字。`} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-edit-tags', group: '存储位置 · 对话框', title: '编辑存储位置标签', desc: '逐行写键和值。停下打字后预览，会搬数据时先说清楚，保存即开始搬。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={ready(tagsMove)} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-edit-tags-unchanged', group: '存储位置 · 对话框', title: '编辑存储位置标签：还没有改', desc: '没有可保存的。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={null} unchanged onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-edit-tags-nothing', group: '存储位置 · 对话框', title: '编辑存储位置标签：不用搬数据', desc: '一句话说完。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={ready(previewNothing)} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-edit-tags-short', group: '存储位置 · 对话框', title: '编辑存储位置标签：改后副本不够', desc: '没有要复制的，但有的文件副本会变少、补不上。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={ready(tagsShort)} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-edit-tags-computing', group: '存储位置 · 对话框', title: '编辑存储位置标签：正在算', desc: '算出来或者不等了之后才能保存。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={computing} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-edit-tags-failed', group: '存储位置 · 对话框', title: '编辑存储位置标签：没算出来', desc: '说明原因，可以重新算，也可以直接保存。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={failed} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-check-every', group: '存储位置 · 对话框', title: '设置定期检查', desc: '网盘自己设了每 90 天：说明一轮读多少、网盘上是流量和时间。', bare: true, el: <CheckEveryDialog l={cloud} global={null} builtin={30 * 24 * 3600_000} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-check-every-off', group: '存储位置 · 对话框', title: '设置定期检查：不定期检查', desc: '选了不定期检查：说明冷数据坏了不会被发现。', bare: true, el: <CheckEveryDialog l={{ ...ssd, checkEvery: 'off', checkEveryFrom: 'location', checkEverySetting: 'off' }} global={7 * 24 * 3600_000} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-check-every-follow-off', group: '存储位置 · 对话框', title: '设置定期检查：跟随的文件系统级是不定期检查', desc: '跟随的那一层不定期检查：不说开销，说明后果。', bare: true, el: <CheckEveryDialog l={{ ...ssd, checkEvery: 'off', checkEveryFrom: 'global', checkEverySetting: null, checkDue: null }} global="off" builtin={30 * 24 * 3600_000} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-check-every-unread', group: '存储位置 · 对话框', title: '设置定期检查：读不到文件系统级设置、保存失败', desc: '不知道跟随的是什么时照实说；保存没成功时原因留在对话框里。', bare: true, el: <CheckEveryDialog l={ssd} global={null} globalError="连不上常驻进程" error="周期至少 1 天（两轮定期检查之间本来就至少隔一天）" onCancel={noop} onSave={noop} /> },
  { id: 'dlg-reserve', group: '存储位置 · 对话框', title: '设置保留空间', desc: '', bare: true, el: <ReserveDialog l={ssd} global={{ size: { value: 20, unit: 'GiB' }, percent: null }} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-reserve-unread', group: '存储位置 · 对话框', title: '设置保留空间：读不到文件系统级设置', desc: '不知道沿用的是什么时照实说，不说成没有设置。', bare: true, el: <ReserveDialog l={ssd} global={null} globalError="连不上常驻进程" onCancel={noop} onSave={noop} /> },
  { id: 'dlg-reserve-builtin-failed', group: '存储位置 · 对话框', title: '设置保留空间：文件系统级没设置、保存失败', desc: '文件系统级设置没有时写出内置默认；保存没成功时原因留在对话框里。', bare: true, el: <ReserveDialog l={ssd} global={null} builtin={{ size: { value: 1, unit: 'GiB' }, percent: null }} error="设置保留空间没有成功：比例要在 0 到 100 之间" onCancel={noop} onSave={noop} /> },
  { id: 'dlg-action', group: '存储位置 · 对话框', title: '需要处理（网盘重新登录）', desc: '', bare: true, el: <NeedsActionDialog l={cloud} onAuth={noop} onScan={noop} onLater={noop} onCheck={noop} /> },
  { id: 'dlg-reject', group: '存储位置 · 对话框', title: '上线被拒绝', desc: '身份标记不符：读到的是这个文件系统里另一个存储位置的标记。', bare: true, el: <OnlineRejectedDialog expected={{ name: wd8t.name, id: wd8t.id }} actual={{ name: seagate.name, id: seagate.id }} dir="/mnt/wd8t" autoBack onClose={noop} onRetry={noop} /> },
  { id: 'dlg-reject-unknown', group: '存储位置 · 对话框', title: '上线被拒绝（不认识的盘）', desc: '读到的标记不属于这个文件系统里的任何存储位置；驱动没有目录这一项时不显示目录；它是用户自己下线的，不会自动恢复。', bare: true, el: <OnlineRejectedDialog expected={{ name: wd8t.name, id: wd8t.id }} actual={{ id: '2b7d…c04f' }} onClose={noop} onRetry={noop} /> },
  { id: 'dlg-offline', group: '存储位置 · 对话框', title: '下线前的检查（有唯一副本）', desc: '列出下线后读不到的数据，确认后才能继续。', bare: true, el: <TakeOfflineDialog l={wd8t} affected={wd8tOnly} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-offline-ago', group: '存储位置 · 对话框', title: '下线前的检查（数字是几分钟前的）', desc: '副本很多、还没重新数完：说明是什么时候数的。', bare: true, el: <TakeOfflineDialog l={healthy[1]} affected={[]} countedAgo="3 分钟前" onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-offline-safe', group: '存储位置 · 对话框', title: '下线前的检查（没有风险）', desc: '', bare: true, el: <TakeOfflineDialog l={healthy[1]} affected={[]} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-drain', group: '存储位置 · 对话框', title: '排空（有一部分搬不走）', desc: '说清搬到哪里、哪些搬不走、为什么、怎么办；仍可以开始：能搬的先搬，排空保持未完成。没有设置备用存储位置，不问用不用。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly)} fallback={null} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-fallback', group: '存储位置 · 对话框', title: '排空（一部分放到备用存储位置）', desc: '设置了备用存储位置 media=ssd：默认勾上，另一块机械硬盘离线时，保底份数需要的那部分先放到内置 SSD 上，排空能完成。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainWithFallback)} fallback="media=ssd" fallbackMatched={[ssd.name]} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-fallback-off', group: '存储位置 · 对话框', title: '排空（这次不用备用存储位置）', desc: '取消勾选后重新预览：说明这部分会留在这里。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainNoFallback)} fallback="media=ssd" fallbackMatched={[ssd.name]} allowFallback={false} {...drainOps} /> },
  { id: 'dlg-drain-computing', group: '存储位置 · 对话框', title: '排空：正在算', desc: '副本很多时要算几秒：显示进度，可以不等了；这时还不能开始。', bare: true, el: <DrainDialog l={drainable} preview={computing} fallback="media=ssd" fallbackMatched={[ssd.name]} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-queued', group: '存储位置 · 对话框', title: '排空：在排队', desc: '一次只算一个预览，前一个没算完时排队。', bare: true, el: <DrainDialog l={drainable} preview={queued} fallback={null} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-failed', group: '存储位置 · 对话框', title: '排空：没算出来', desc: '说明原因，可以重新算，也可以直接开始。', bare: true, el: <DrainDialog l={drainable} preview={failed} fallback={null} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-stopped', group: '存储位置 · 对话框', title: '排空：用户不等了', desc: '没有算完也可以开始，也可以重新算。', bare: true, el: <DrainDialog l={drainable} preview={stopped} fallback={null} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-stale', group: '存储位置 · 对话框', title: '排空：算好之后情况变了', desc: '有别的存储位置离线、上线或改了设置：说明数字可能不对，可以重新算。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly, true)} fallback={null} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-offline', group: '存储位置 · 对话框', title: '排空（它离线着）', desc: '照样可以开始，先说明只有这里有的数据要等它上线之后才搬得走。', bare: true, el: <DrainDialog l={{ ...drainable, observed: 'offline' }} preview={ready(drainOffline)} fallback={null} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-ask-none', group: '存储位置 · 对话框', title: '排空（备用存储位置没有符合的）', desc: '设置了备用存储位置 media=ssd，但现在没有符合的存储位置：照样问，勾着时提醒这样的副本放不下、排空不会完成。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly)} fallback="media=ssd" fallbackMatched={[]} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-policy-loading', group: '存储位置 · 对话框', title: '排空：还在读放置策略', desc: '还不知道要不要问用不用备用存储位置：预览照常显示，这时还不能开始。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly)} fallback={null} policyLoading allowFallback {...drainOps} /> },
  { id: 'dlg-drain-policy-unknown', group: '存储位置 · 对话框', title: '排空（读不到放置策略）', desc: '不知道有没有设置备用存储位置：照样问（默认勾上），并说明读不到；设置了时按勾选做。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly)} fallback={null} policyError="连不上常驻进程" allowFallback {...drainOps} /> },
  { id: 'dlg-drain-named', group: '存储位置 · 对话框', title: '排空（设置点名了它）', desc: '有副本要求和备用存储位置点名它：说是哪些、怎样会让排空完不成，有去放置策略页的按钮。', bare: true, el: <DrainDialog l={{ ...drainable, namedBy: oldDiskNamed.namedBy }} preview={ready(drainNamed)} fallback={null} allowFallback {...drainOps} /> },
  { id: 'dlg-drain-empty', group: '存储位置 · 对话框', title: '排空（这里没有副本）', desc: '没有要搬的，一句话说完；不问用不用备用存储位置。', bare: true, el: <DrainDialog l={{ ...oldDiskDrained, desired: 'enabled' }} preview={ready(previewNothing)} fallback="media=ssd" fallbackMatched={[ssd.name]} allowFallback {...drainOps} /> },
  { id: 'dlg-remove', group: '存储位置 · 对话框', title: '移除（已排空）', desc: '', bare: true, el: <RemoveDialog l={oldDiskDrained} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-remove-waiting', group: '存储位置 · 对话框', title: '移除（还有文件等着回收）', desc: '排空刚完成时，搬走的旧文件还在等宽限期，这时还不能移除，说明原因。', bare: true, el: <RemoveDialog l={oldDiskDrained} pendingDeleteCount={12_580} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-remove-quarantined', group: '存储位置 · 对话框', title: '移除（还有被隔离的副本）', desc: '已经排空，这里还有检查时隔离的副本：它们不挡移除，对话框先说明有几份，移除时记录丢掉、文件留在存储位置里。', bare: true, el: <RemoveDialog l={{ ...oldDiskDrained, quarantinedCount: 3 }} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-remove-named', group: '存储位置 · 对话框', title: '移除（还被点名）', desc: '已经排空，但有副本要求和备用存储位置点名它：列出是哪些，先改掉才能移除。', bare: true, el: <RemoveDialog l={{ ...oldDiskDrained, namedBy: ['副本要求 归档（第 3 条 · 预期位置）', '备用存储位置'] }} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force', group: '存储位置 · 对话框', title: '强制移除（会丢失数据）', desc: '先说会永久读不到多少，列出其中一些文件（最多 20 个）；要输入名称并再确认一次，避免被随手点掉。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeLosing)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-safe', group: '存储位置 · 对话框', title: '强制移除（没有数据读不到）', desc: '没有排空就移除，但这里的数据别处都有：只要输入名称。', bare: true, el: <ForceRemoveDialog l={healthy[1]} preview={ready(removeSafe)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-unreadable', group: '存储位置 · 对话框', title: '强制移除（要等别的存储位置上线、只剩被隔离的副本）', desc: '这两种不算丢失，分开说；同样要再确认一次。', bare: true, el: <ForceRemoveDialog l={{ ...healthy[1], quarantinedCount: 2 }} preview={ready(removeUnreadable)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-worse', group: '存储位置 · 对话框', title: '强制移除：确认之后变多了，没有移除', desc: '服务端按移除那一刻重新数，会读不到的和确认过的不一样就拒绝：说从多少变成多少，看过新的数字、重新勾选再确认。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeWorse)} refused={{ error: '', lost: removeLosing.lost.count, unreadable: 0, quarantinedOnly: 0 }} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-others', group: '存储位置 · 对话框', title: '强制移除：确认之后换了一些数据，没有移除', desc: '个数和确认时一样，但不是同一些数据：照服务端说的原因说明，看过现在的清单、重新勾选再确认。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeOthers)} refused={{ error: '预览之后情况变了（例如这里有了新的数据，或者别的存储位置离线了），会读不到的和确认过的不是同一些：现在是 1224 个 object 丢失、0 个要等别的存储位置上线才读得到、0 个不能再从这里被隔离的副本恢复。重新预览再决定', lost: removeLosing.lost.count, unreadable: 0, quarantinedOnly: 0 }} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-refused', group: '存储位置 · 对话框', title: '强制移除：别的原因没有移除', desc: '照服务端给的原因说。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeLosing)} refused={{ error: '元数据库正忙', lost: removeLosing.lost.count, unreadable: 0, quarantinedOnly: 0 }} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-computing', group: '存储位置 · 对话框', title: '强制移除：正在算', desc: '算出来之前不能移除。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={computing} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-stopped', group: '存储位置 · 对话框', title: '强制移除：用户不等了', desc: '说不出会读不到什么，不能移除，只能重新算。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={stopped} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-failed', group: '存储位置 · 对话框', title: '强制移除：没算出来', desc: '说明原因；不能移除，只能重新算。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={failed} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-stale', group: '存储位置 · 对话框', title: '强制移除：算好之后情况变了', desc: '重新算之前不能移除。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeLosing, true)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-settings', group: '存储位置 · 对话框', title: '强制移除：放置设置读不懂', desc: '会读不到哪些数据照样说得出，说不出别处要补多少；仍可以移除。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeSettingsUnreadable)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-named', group: '存储位置 · 对话框', title: '强制移除（还被点名）', desc: '点名它的设置不挡强制移除，先说明移除之后会怎样。', bare: true, el: <ForceRemoveDialog l={{ ...healthy[1], namedBy: ['副本要求 归档（第 3 条 · 预期位置）'] }} preview={ready(removeSafe)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force-named-fallback', group: '存储位置 · 对话框', title: '强制移除（只有备用存储位置点名它）', desc: '没有条目点名它，不说条目未达成：说明备用存储位置少了它会怎样。', bare: true, el: <ForceRemoveDialog l={{ ...healthy[1], namedBy: ['备用存储位置'] }} preview={ready(removeSafe)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  { id: 'pol-list', group: '放置策略', title: '绑定、副本要求、新文件规则', desc: '文件标签绑定到策略的五个部分；每一部分用最前面命中并设置了它的绑定，都没有就用文件系统级设置。↑↓ 调整顺序。最后一条新文件规则的目录已被删除，规则失效，等用户处理。', el: <PolicyStory /> },
  { id: 'pol-edit', group: '放置策略', title: '编辑绑定：加上预期位置', desc: '第 3 条原来只设了不建读缓存，这次加上“只存一份”；其余三部分关着。保存按钮上方是保存后会怎样：有一份在离线的盘上，多余的现在不回收，单独说明以后会回收多少。', el: <PolicyStory draft={draftRecording} label="第 3 条" preview={preview} /> },
  { id: 'pol-conflict', group: '放置策略', title: '编辑绑定：保底份数多于预期位置能凑出的', desc: '保存时提示，但可以保存：多出的份数靠写缓存或备用存储位置补，都凑不够时这些文件的写入失败，不悄悄少存。', el: <PolicyStory draft={draftConflict} label="第 3 条" preview={previewConflict} /> },
  { id: 'pol-nospace', group: '放置策略', title: '编辑绑定：目标空间不足', desc: '', el: <PolicyStory draft={draftRecordingOffsite} label="第 3 条" preview={previewNoSpace} /> },
  { id: 'pol-window', group: '放置策略', title: '编辑绑定：写回缓存', desc: '同时写 0 份持久副本、写缓存 SSD 一份、保底 1 份：写入只写写缓存，持久副本由后台复制；写好时还没有持久副本，提示持久性窗口。', el: <PolicyStory draft={draftWriteCache} label="第 4 条" notes={writeCacheNotes} /> },
  { id: 'pol-zero', group: '放置策略', title: '编辑绑定：没有写缓存却同时写 0 份', desc: '什么都不会写，报错，不能保存。', el: <PolicyStory draft={draftZeroNoCache} label="第 4 条" notes={zeroNoCacheNotes} /> },
  { id: 'pol-fs', group: '放置策略', title: '编辑文件系统级设置', desc: '没有文件标签条件；关着的部分用内置默认。', el: <PolicyStory draft={draftFs} target="fs" /> },
  { id: 'pol-now', group: '放置策略', title: '现在的后端', desc: '后端现在给得出的样子：绑定、副本要求、文件系统级设置和命中的文件数都有；绑定的“预期位置是否达成”、存储形态标“未实现”。备用存储位置和现在放在那里的副本写在表格下面。', el: <PolicyStory now /> },
  { id: 'pol-move', group: '放置策略', title: '调整顺序：先看预览', desc: '点 ↑↓ 不马上改，先在表格下面给出保存后会怎样，确认后才保存。这两条设置的部分不重叠，换顺序不影响任何文件。', el: <PolicyStory pending={pendingMove} /> },
  { id: 'pol-delete', group: '放置策略', title: '删除绑定：先看预览', desc: '删除也先给出预览：命中的文件改用排在后面的绑定或文件系统级设置，持久副本变少时单独提醒。', el: <PolicyStory pending={pendingDelete} /> },
  { id: 'pol-placement-preview', group: '放置策略', title: '编辑副本要求：保存后会怎样', desc: '改一个正在用的副本要求，编辑器下面给出用到它的文件要复制和回收的数据；目标空间不够时提醒，照样可以保存。', el: <PolicyStory requirement={{ ...replicaRequirements.find((r) => r.name === '异地')!, clauses: [...replicaRequirements.find((r) => r.name === '异地')!.clauses, { n: 1, selector: 'media=ssd', spreadBy: '', matched: ['内置 SSD'] }] }} requirementPreview={requirementPreview} /> },
  { id: 'pol-placement', group: '放置策略', title: '编辑副本要求', desc: '每个条目一句填空的话；有一个条目的选择器没有匹配到任何存储位置。', el: <PolicyStory requirement={replicaRequirements.find((r) => r.name === '磁带归档')!} /> },
  { id: 'pol-placement-named', group: '放置策略', title: '编辑副本要求：点名存储位置', desc: '不写标签条件，从列表里勾选：记的是存储位置本身，之后改名不受影响。现在不能写的注明状态。', el: <PolicyStory requirement={replicaRequirements.find((r) => r.name === '随身和网盘')!} /> },
  { id: 'pol-placement-named-removed', group: '放置策略', title: '编辑副本要求：点名的已经移除', desc: '点名的存储位置里有一个被强制移除了：显示“已移除的存储位置”，只能去掉；每个各一份的条目算未达成。', el: <PolicyStory requirement={requirementNamesRemoved} /> },
  { id: 'pol-list-named-removed', group: '放置策略', title: '副本要求点名的已经移除（列表）', desc: '强制移除之后，列表里照样看得出哪个副本要求还点名它：每个各一份的算未达成；挑一份的剩下的够，只提示去掉或换掉，剩下的在排空就也算未达成；窄屏上这句说明折行，不撑宽页面。', el: <PolicyStory requirements={[requirementNamesRemoved, requirementNamesRemovedMet, requirementNamesRemovedDraining, ...replicaRequirements]} /> },
  { id: 'pol-fs-named', group: '放置策略', title: '编辑文件系统级设置：备用存储位置点名', desc: '备用存储位置也可以从列表里勾选。', el: <PolicyStory draft={draftFsNamed} target="fs" /> },
  { id: 'pol-placement-used', group: '放置策略', title: '编辑副本要求：还在用的不能删', desc: '被预期位置或缓存引用着，“删除”不可点，并说明要先改掉引用。', el: <PolicyStory requirement={replicaRequirements.find((r) => r.name === '异地')!} /> },
  { id: 'pol-focus', group: '放置策略', title: '从存储位置详情点了一个副本要求', desc: '存储位置详情里“匹配的副本要求”只写名字（悬停看完整定义），点了到这里，那个副本要求加底色；滚到它由切换页面的外层做。', el: <PolicyStory focus="异地" /> },
  { id: 'pol-orphans', group: '放置策略', title: '失效的规则很多', desc: '超过 3 条时折叠起来，只显示条数，点开再看。', el: <PolicyStory rules={manyOrphans} /> },
  { id: 'apply-rules', group: '放置策略', title: '对已有文件应用：确认改动', desc: '改动按组、按子目录汇总；“覆盖非规则的标签”和“硬链接的各条路径算出的不同”（只在有这样的文件时列出）默认不选。可以按组、子目录或单个文件取消（展开 2024 看文件）；改了选择后放置影响要重新算，算完才能开始。', el: <ApplyRulesStory data={applyRecordings} open={['add:2024']} /> },
  { id: 'apply-nothing', group: '放置策略', title: '对已有文件应用：没有要改的', desc: '', el: <ApplyRulesStory data={applyNothing} /> },
  { id: 'dlg-reattach-rules', group: '放置策略', title: '把失效的规则重新设到别的目录', desc: '在文件系统里选一个目录；已经有自己规则的目录不能选，说明原因。', bare: true, el: <ReattachRulesDialog rules={newFileRules[2]} picker={{ path: ['下载'], dirs: ['整理', '种子'] }} taken onOpen={noop} onUp={noop} onCancel={noop} onAttach={noop} /> },
  { id: 'task-busy', group: '任务与维护', title: '有任务在跑', desc: '调和、排空有进度；两天前的检查发现 3 份损坏，已自动修复（隔离），另有一批接入不上。被隔离的副本列在下面：一份已在别处补齐，一份等待补齐，一份要删除后才能在原处补（它只能放在那块盘上）。', el: <TasksStory data={tasksBusy} /> },
  { id: 'task-idle', group: '任务与维护', title: '空闲', desc: '', el: <TasksStory data={tasksIdle} /> },
  { id: 'task-loss', group: '任务与维护', title: '检查发现丢失', desc: '5 份副本有问题：3 份已自动修复（隔离）；另外 2 个 object 没有好副本，已丢失，记录不动。副本的结论和 object 的结论分开写，并列出受影响的文件。', el: <TasksStory data={tasksLoss} /> },
  { id: 'task-paused', group: '任务与维护', title: '一个存储位置大量丢失，自动修复暂停', desc: '网盘一次丢了 12,480 份副本，多半是路径、挂载或账号出了问题：暂停对它的自动修复，这些副本不隔离，提示用户先检查、修好后重新检查；确认真的丢了再点“照常修复”。一次丢失至少 10 份、并且不少于这个存储位置这次核对的副本的 5% 算大量。', el: <TasksStory data={tasksPaused} /> },
  { id: 'task-recovered', group: '任务与维护', title: '元数据库刚恢复，检查还没做完', desc: '恢复保护：做完之前不删除任何文件、不移除任何副本；检查正在进行时不显示“现在检查”。', el: <TasksStory data={{ ...tasksRecovered, checking: true, running: tasksChecking.running }} /> },
  { id: 'task-recovered-waiting', group: '任务与维护', title: '恢复之后有存储位置没查全', desc: '保护还在，写出在等哪些存储位置；可以再检查，或者确认之后解除。', el: <TasksStory data={tasksRecoveredWaiting} /> },
  { id: 'dlg-lift-hold', group: '任务与维护', title: '确认解除恢复保护', desc: '说明解除之后的后果。', bare: true, el: <LiftRecoveryHoldDialog missing={['usb-a', 'archive']} onCancel={noop} onConfirm={noop} /> },
  { id: 'task-paused-corrupt-only', group: '任务与维护', title: '自动修复暂停着，只剩损坏的副本', desc: '暂停时丢失的副本后来都没有记录了（比如文件被删除），暂停的存储位置上只剩暂缓修复的损坏副本：不再说“一次丢失了 0 份”，说明为什么还暂停着、怎样解除。', el: <TasksStory data={tasksPausedCorruptOnly} /> },
  { id: 'task-boost', group: '任务与维护', title: '加速模式已开', desc: '延迟落盘，显示未落盘数据和窗口。', el: <TasksStory data={tasksBoosted} /> },
  { id: 'task-periodic-running', group: '任务与维护', title: '一轮定期检查正在进行', desc: '定期检查的卡片说这一轮正在核对、下一轮在它结束之后，不说“已经到期”，也不把它正在读的当成下一轮要读的。', el: <TasksStory data={{ ...tasksBackend, running: [...(tasksBackend.running ?? []), { id: '12', name: '定期检查', desc: '常驻进程按轮核对最后核对时间早于周期的副本，做完自动修复', percent: 36, state: '已核对 840 / 2,310 份副本', paused: false, cancellable: true }], periodic: periodicRunning }} /> },
  { id: 'task-running-check', group: '任务与维护', title: '手动开始的检查做到一半', desc: '点了“检查”：它在后台跑，“后台任务”里有进度，可以取消（取消的检查不算“上次检查”）；“检查”按钮照常能点，再点会排在它后面。', el: <TasksStory data={tasksChecking} /> },
  { id: 'task-paused-limited', group: '任务与维护', title: '暂停和限速', desc: '调和暂停着（停在两份之间，点“继续”接着做），检查限速 20 MiB/s；回收只删东西，没有“限速”。全部暂停时按钮变成“全部继续”。', el: <TasksStory data={tasksPausedLimited} /> },
  { id: 'task-queued', group: '任务与维护', title: '手动开始的任务在排队', desc: '检查在跑时又点了“检查”、又照常修复网盘：同组的任务同时只跑一个，它们排在后面，等它结束按先后开始，排着时可以取消；“检查”已经排着，按钮显示已排队（再点也只是并进那一次）。', el: <TasksStory data={tasksQueued} queuedActions={['check']} /> },
  { id: 'task-backend', group: '任务与维护', title: '现在的后端：检查发现丢失', desc: '后端现在给得出的样子：手动开始的和常驻进程自己发起的任务都列出，有进度、能取消，没在做的说下次什么时候做；检查做完自动修复（隔离了 2 份），一个 object 没有好副本，受影响的文件给不出；回收预览、加速模式、孤儿检查标“未实现”。没有被隔离的副本时不显示那一块。', el: <TasksStory data={tasksBackend} /> },
  { id: 'task-backend-quarantined', group: '任务与维护', title: '现在的后端：被隔离的副本很多', desc: '上次检查隔离了 2 份。被隔离的副本有 245 份，接口只给最晚隔离的一部分，卡片的合计、“要删除后才能补”的份数和“还有几份没有列出”按全部算；“全部删除”删全部。有一份没有文件指向它。', el: <TasksStory data={tasksBackendQuarantined} /> },
  { id: 'task-periodic-off', group: '任务与维护', title: '定期检查关掉了', desc: '文件系统级设成了不定期检查：说明没有另设周期的存储位置都不查、冷数据坏了不会被发现；上一轮（关掉之前）发现一个 object 没有好副本，照实写出来，还有一份没有隔离。', el: <TasksStory data={{ ...tasksIdle, periodic: periodicOff }} /> },
  { id: 'dlg-task-limit', group: '任务与维护 · 对话框', title: '给一种任务限速', desc: '不限速或每秒最多几 MiB；说明限速按任务种类记在文件系统的设置里，以后的同种任务也按它，前台的读写不受限。', bare: true, el: <TaskLimitDialog kindName="完整性检查" limit={20 * 1024 * 1024} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-task-limit-reconcile', group: '任务与维护 · 对话框', title: '给调和限速', desc: '调和的限速对常驻进程发起的调和和手动开始的重新规划都起作用，名字说清楚。', bare: true, el: <TaskLimitDialog kindName="调和和重新规划" limit={20 * 1024 * 1024} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-periodic', group: '任务与维护 · 对话框', title: '设置定期检查（文件系统级）', desc: '用内置默认、每几天、不定期检查三选一；说明开销。', bare: true, el: <PeriodicCheckDialog setting={null} builtin={30 * 24 * 3600_000} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-periodic-off', group: '任务与维护 · 对话框', title: '设置定期检查：不定期检查、保存失败', desc: '选了不定期检查时说明后果；保存没成功时原因留在对话框里。', bare: true, el: <PeriodicCheckDialog setting="off" builtin={30 * 24 * 3600_000} error="保存没有成功：周期至少 1 天（两轮定期检查之间本来就至少隔一天）" onCancel={noop} onSave={noop} /> },
  { id: 'task-never-checked', group: '任务与维护', title: '现在的后端：还没有检查过', desc: '没有做完过一次检查时不显示数字。', el: <TasksStory data={tasksNeverChecked} /> },
  { id: 'dlg-delete-quarantined', group: '任务与维护 · 对话框', title: '删除被隔离的副本', desc: '任务页里选中被隔离的副本后点删除。说明删了找不回来；丢失的副本只删记录，删后放回不会自动认回；只能补在原处的会在删除后补一份。', bare: true, el: <DeleteQuarantinedDialog summary={summarize(tasksBusy.quarantined.concat(tasksLoss.quarantined.slice(2)))} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-shorten-grace', group: '任务与维护 · 对话框', title: '用更短的宽限期回收', desc: '必须显式确认，并说明正在读取的文件会读失败；只对这一次生效。', bare: true, el: <ShortenGraceDialog graceMinutes={5} onCancel={noop} onConfirm={noop} /> },
  { id: 'mnt-normal', group: '挂载', title: '有四个挂载', desc: '一个被外部卸载；一个要自动挂载、常驻进程启动时没挂上（挂载点不在了），写明原因。两种都可以重新挂载或清除记录。每一行都可以勾选或取消自动挂载。', el: <MountsStory data={mountsData} /> },
  { id: 'mnt-config-error', group: '挂载', title: '本机配置看不懂', desc: '记自动挂载的文件读不了或看不懂：常驻进程照常运行，启动时没有自动挂载；说明原因和怎么办，不能勾选自动挂载，那个文件不会被改写。', el: <MountsStory data={mountsConfigError} /> },
  { id: 'mnt-foreground', group: '挂载', title: '前台运行的 mount', desc: '没有 serve，由前台运行的 mount 管理挂载：命令行上给的那个只在这次运行里有效，“自动挂载”不能勾选并说明原因；本机配置里记着的照常自动挂上。', el: <MountsStory data={mountsForeground} /> },
  { id: 'mnt-empty', group: '挂载', title: '还没有挂载', desc: '', el: <MountsStory data={mountsEmpty} /> },
  { id: 'mnt-win', group: '挂载', title: 'Windows', desc: '挂载点是盘符，没有“允许其他用户访问”。', el: <MountsStory data={mountsWindows} /> },
  { id: 'mnt-mac', group: '挂载', title: 'macOS', desc: '失败原因里写的是 macFUSE。', el: <MountsStory data={mountsMac} /> },
  { id: 'mnt-busy', group: '挂载', title: '正在挂载', desc: '请求发出去了，“挂载”不能再点。', el: <MountsStory data={mountsData} busy /> },
  { id: 'mnt-pick-notempty', group: '挂载', title: '选中的目录不空', desc: '不空的目录不能作挂载点（挂上去会盖住里面原来的内容），“用选中的目录作挂载点”不可点，并说明原因。', el: <MountsStory data={mountsPickerNotEmpty} /> },
  { id: 'mnt-pick-error', group: '挂载', title: '有个目录读不了', desc: '打开一个没有权限的目录：列表留在原来的目录，上面写明原因。', el: <MountsStory data={mountsPickerError} /> },
  { id: 'mnt-unsupported', group: '挂载', title: '这个版本不能挂载', desc: '不带挂载功能的版本：说明原因和怎么办，提示可以改用 WebDAV；不显示挂载列表和表单。', el: <MountsStory data={mountsUnsupported} /> },
  { id: 'mnt-forbidden', group: '挂载', title: '不允许从这里管理挂载', desc: '没有设置登录，页面又是从别的机器打开的：只有本机能管理挂载和浏览服务器上的目录。', el: <MountsStory data={mountsForbidden} /> },
  { id: 'dlg-unmount', group: '挂载 · 对话框', title: '卸载前确认', desc: '', bare: true, el: <UnmountDialog mountpoint="/mnt/build" host="nas-home" onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-unmount-auto', group: '挂载 · 对话框', title: '卸载一个自动挂载的挂载', desc: '卸载之后它的自动挂载记录一起去掉，常驻进程下次启动时不再挂它。', bare: true, el: <UnmountDialog mountpoint="/mnt/filestore" host="nas-home" autoMount onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-mount-mkdir', group: '挂载 · 对话框', title: '选挂载点时新建目录', desc: '建在服务器上正在浏览的目录里；名字为空、含分隔符、和已有的重名时不能新建。', bare: true, el: <NewMountDirDialog host="nas-home" parent="/mnt" siblings={['filestore', 'build', 'archive', 'backup-old']} onCancel={noop} onCreate={noop} /> },
  { id: 'set-normal', group: '设置', title: '本机，未设置登录', desc: '', el: <SettingsStory data={settingsData} /> },
  { id: 'set-remote', group: '设置', title: '已设置登录、监听在其他地址；上一次快照没放成', desc: '元数据库快照一份也没放成时标红并写出各存储位置的原因，最近一次成功的时间照写。', el: <SettingsStory data={settingsRemote} /> },
  { id: 'set-snapshot-running', group: '设置', title: '元数据库快照正在做', desc: '按钮不能再点。', el: <SettingsStory data={{ ...settingsData, snapshot: { ...snapshotInfo, running: true } }} /> },
  { id: 'set-snapshot-off-failed', group: '设置', title: '不定期做快照，上一次手动做的没放成', desc: '各处都不说“定期”“过一会儿会再试”。', el: <SettingsStory data={{ ...settingsData, snapshot: snapshotOffFailed }} /> },
  { id: 'set-snapshot-cancelled', group: '设置', title: '元数据库快照放下第一份之前取消了', desc: '说已取消，不说没有放成。', el: <SettingsStory data={{ ...settingsData, snapshot: snapshotCancelled }} /> },
  { id: 'set-snapshot-no-location', group: '设置', title: '元数据库快照：还没有存储位置', desc: '下一次写“添加之后才做”，按钮不能点，不标红。', el: <SettingsStory data={{ ...settingsData, snapshot: snapshotNoLocation }} /> },
  { id: 'set-snapshot-newer', group: '设置', title: '存储位置上有恢复之前取的快照', desc: '序号比刚放的大，不清理，提醒用户自己处理。', el: <SettingsStory data={{ ...settingsData, snapshot: snapshotNewerThere }} /> },
  { id: 'set-snapshot-unread', group: '设置', title: '读不到元数据库快照的情况', desc: '', el: <SettingsStory data={{ ...settingsData, snapshot: { error: '连不上常驻进程' } }} /> },
  { id: 'set-defaults-unread', group: '设置', title: '读不到文件系统级设置', desc: '卡片上说明读不到和原因，不标“未实现”。', el: <SettingsStory data={{ ...settingsData, defaults: undefined, defaultsError: '连不上常驻进程' }} /> },
  { id: 'set-unnamed', group: '设置', title: '没有起名字、从未备份、没做过快照', desc: '名称处写“（没有起名字）”；所有者写成 UID:GID。快照设成了不定期做。', el: <SettingsStory data={settingsUnnamed} /> },
  { id: 'dlg-webdav', group: '设置 · 对话框', title: 'WebDAV 使用说明', desc: '地址、登录用哪一组、由启动参数决定。', bare: true, el: <WebdavHelpDialog address="http://127.0.0.1:8080/dav/" enabled auth={false} onClose={noop} /> },
  { id: 'dlg-webdav-off', group: '设置 · 对话框', title: 'WebDAV 使用说明（没有开启）', desc: '说明怎么开启。', bare: true, el: <WebdavHelpDialog address="https://nas.example/dav/" enabled={false} auth onClose={noop} /> },
  { id: 'dlg-fs-name', group: '设置 · 对话框', title: '给文件系统改名', desc: '名称只用来显示；没改动时不能保存，留空是去掉名字。', bare: true, el: <FsNameDialog name="家里的文件" onCancel={noop} onSave={noop} /> },
  { id: 'dlg-snapshot-settings', group: '设置 · 对话框', title: '元数据库快照的设置', desc: '间隔按小时填，可以不定期做；保留份数 1 到 1000；都可以改回内置默认。', bare: true, el: <SnapshotSettingsDialog snapshot={{ ...snapshotInfo, everyBuiltin: false, every: 12 * 3600_000 }} builtin={{ every: 6 * 3600_000, keep: 8 }} onCancel={noop} onSave={noop} /> },
  { id: 'dlg-backup', group: '设置 · 对话框', title: '备份元数据库', desc: '先填好上次备份所在的目录和一个带时间的文件名。', bare: true, el: <BackupDialog host="nas" suggested="/mnt/backup/fs.db.backup-20261005-093000" onCancel={noop} onBackup={noop} /> },
  { id: 'dlg-backup-first', group: '设置 · 对话框', title: '备份元数据库（第一次，目标已存在）', desc: '没有备份过时先填元数据库旁边，并提醒换到别的盘；目标文件已经存在时不覆盖，原因留在对话框里。', bare: true, el: <BackupDialog host="nas" suggested="/home/user/.local/share/filestore/fs.db.backup-20261005-093000" besideDb error="备份失败：/home/user/.local/share/filestore/fs.db.backup-20261005-093000 已存在，不覆盖；换一个文件名" onCancel={noop} onBackup={noop} /> },
  { id: 'dlg-stop', group: '设置 · 对话框', title: '停止常驻进程', desc: '说明停止之后什么不能用、要到哪台机器上重新启动。', bare: true, el: <StopDialog host="nas" mountCount={2} onCancel={noop} onStop={noop} /> },
  { id: 'shell-lost', group: '通用', title: '连不上常驻进程', desc: '连续几次请求失败后，页面顶部说明连不上、数据停在什么时候，侧栏的状态变红；可以手动重新连接。页面内容照常显示（是旧的）。', el: <ShellStory state="lost" /> },
  { id: 'shell-notices', group: '通用', title: '操作结果', desc: '页面顶部列出刚做的操作的结果：成功的几秒后自己消失，失败的写明原因，留着直到关掉（点“关闭”试试）。', el: <ShellStory state="notices" /> },
  { id: 'page-loading', group: '通用', title: '读取中', desc: '', el: <ShellStory state="loading" /> },
  { id: 'page-load-failed', group: '通用', title: '读取失败', desc: '写明读的是什么、服务端给的原因，可以重试。', el: <ShellStory state="failed" /> },
  { id: 'dlg-ni', group: '通用', title: '未实现（带原因和替代做法）', desc: '点了后端还没有的操作时弹出，只说明现在做不了。', bare: true, el: <NotImplementedDialog feature="下线存储位置" reason="（这里写为什么还没有，示意文字）" alternative="（这里写现在能用的替代做法；没有就不写）" autoFocus={false} onClose={noop} /> },
  { id: 'dlg-ni-min', group: '通用', title: '未实现（只有功能名）', desc: '', bare: true, el: <NotImplementedDialog feature="编辑文件标签" autoFocus={false} onClose={noop} /> },
  { id: 'dlg-ni-live', group: '通用', title: '未实现（真实弹出）', desc: '点按钮会盖住整个页面弹出，点“知道了”、遮罩或按 Esc 关闭。真实界面里用 notImplemented(功能名, { reason, alternative }) 调用。', bare: true, el: <div className="fs"><div className="row"><button type="button" className="btn" onClick={() => notImplemented('下线存储位置', { reason: '（原因，示意文字）', alternative: '（替代做法，示意文字）' })}>下线</button><button type="button" className="btn" onClick={() => notImplemented('编辑文件标签')}>编辑标签</button><NotImplementedHost /></div></div> },
  { id: 'part-infotip', group: '通用', title: '说明提示（小“i”）', desc: '用来解释界面里的状态词，触屏和键盘都能用：点一下展开，再点一下、按 Esc、点别处或焦点移走收起；鼠标移上去也会展开。不再只靠浏览器自带的悬停提示。文件详情里 tile 格子的说明（鼠标移上去立即显示）是另一种：格子太多，整个格子区共用一个说明框。', el: <InfoTipShowcase /> },
]

function Item({ s }: { s: Story }) {
  return (
    <section id={s.id} style={{ marginBottom: 40 }}>
      <h3 style={{ margin: '0 0 4px', fontSize: 16 }}>{s.group}：{s.title}</h3>
      {s.desc && <p style={{ margin: '0 0 12px', color: '#5a6169', fontSize: 13 }}>{s.desc}</p>}
      <div style={{ background: s.bare ? '#f4f4f0' : '#fff', border: '1px dashed #c9cac3', borderRadius: 12, padding: s.bare ? 24 : 0, overflow: 'hidden' }}>{s.el}</div>
    </section>
  )
}

export function Showcase() {
  const groups = [...new Set(stories.map((s) => s.group))]
  return (
    <div style={{ font: '14px/1.55 "Noto Sans SC", Inter, system-ui, sans-serif', color: '#1d2227', maxWidth: 1280, margin: '0 auto', padding: '32px 24px' }}>
      <h1 style={{ margin: '0 0 6px' }}>界面展示</h1>
      <p style={{ margin: '0 0 16px', color: '#5a6169' }}>各视图在各种状态下的样子。示意数据，不连接服务。文件系统“{filesystem.name}”，示意时刻 {date(NOW)} {dateTime(NOW).slice(6)}（本地时间）。</p>
      <nav aria-label="目录" style={{ display: 'flex', flexDirection: 'column', gap: 8, marginBottom: 28 }}>
        {groups.map((g) => (
          <div key={g} style={{ display: 'flex', flexWrap: 'wrap', gap: 12, alignItems: 'baseline' }}>
            <b style={{ minWidth: 88 }}>{g}</b>
            {stories.filter((s) => s.group === g).map((s) => <a key={s.id} href={`#${s.id}`} style={{ color: '#1b5e7a' }}>{s.title}</a>)}
          </div>
        ))}
      </nav>
      {stories.map((s) => <Item key={s.id} s={s} />)}
    </div>
  )
}
