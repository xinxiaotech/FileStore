import { undeletable } from '../../fixtures/locations'
import { useState } from 'react'
import { NOW } from '../../fixtures/locations'
import { periodicOff, periodicRunning, tasksBackend, tasksBackendQuarantined, tasksBoosted, tasksBusy, tasksChecking, tasksIdle, tasksLoss, tasksMerging, tasksNeverChecked, tasksPaused, tasksPausedCorruptOnly, tasksPausedLimited, tasksQueued, tasksRecovered, tasksRecoveredWaiting } from '../../fixtures/tasks'
import { unreadSeagate, unreadTooMany, waitingOnlyTogether, waitingTogether, waitingUsb } from '../../fixtures/waiting'
import type { MaintainAction, TasksData } from '../../model/tasks'
import { ReleaseRecoveryHoldDialog, TasksView } from '../../views/TasksView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

function TasksStory({ data, busy, queuedActions }: { data: TasksData; busy?: MaintainAction[]; queuedActions?: MaintainAction[] }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="tasks" badges={(data.check?.lostObjects ?? 0) > 0 || data.repairPaused.length > 0 || (data.quarantined?.length ?? 0) > 0 ? { tasks: 1 } : {}} last={last}>
      <TasksView data={data} now={NOW} busy={busy} queuedActions={queuedActions} onTask={(id, a) => setLast(`${a}：${id}`)} onPauseAll={() => setLast('全部暂停')} onDeleteNow={() => setLast('现在就全部删')} onMaintain={(w) => setLast(w)} onDeleteWaiting={(w) => setLast(`不等 ${w.location} 了，直接删`)} onDeleteQuarantined={(w) => setLast(w === 'all' ? '删除全部被隔离的副本（先弹出确认）' : `删除被隔离的副本 ${w.length} 份（先弹出确认）：${w.join('、')}`)} onResumeRepair={(l) => setLast(`继续修复 ${l}`)} onLiftHold={() => setLast('解除恢复后保护（先弹出确认）')} onBoost={(l) => setLast(`加速模式：${l}`)} onOpenFile={(f) => setLast(`打开文件：${f}`)} onSetPeriodic={() => setLast('设置定期检查')} />
    </Framed>
  )
}

export default {
  id: 'tasks',
  title: '任务与维护',
  order: 140,
  stories: [
    { id: 'task-busy', title: '有任务在跑', desc: '调和、排空有进度；两天前的检查发现 3 份损坏，已自动修复（隔离），另有一批读不到。被隔离的副本列在下面：一份已在别处补齐，一份等待补齐，一份要删除后才能在原处补（它只能放在那块盘上）。', el: <TasksStory data={tasksBusy} /> },
    { id: 'task-idle', title: '空闲', desc: '', el: <TasksStory data={tasksIdle} /> },
    { id: 'task-delete-stuck', title: '有的旧数据删不掉', desc: '等待删除的表里写明原因、多久了、怎么办，别的照常删。', el: <TasksStory data={{ ...tasksIdle, pendingDeletes: [{ ...undeletable, locationId: 'old', location: '旧盘 sdb1', offline: false }] }} /> },
    { id: 'task-waiting', title: '有副本要等存储位置上线才能删', desc: '按在等哪个存储位置分开写：两类各多少、占着哪里、涉及哪些文件；上线之后自动删。没有在等的时不显示这张卡片。', el: <TasksStory data={{ ...tasksIdle, waiting: [waitingUsb] }} /> },
    { id: 'task-unread', title: '其他副本读不出来，先不删', desc: '多余或到期的副本，靠来确认的别的副本读不出来：不是在等谁上线，写出多少、读不出来的在哪里，请用户看看那些盘。', el: <TasksStory data={{ ...tasksIdle, unread: unreadSeagate }} /> },
    { id: 'task-unread-too-many', title: '读不出来的太多', desc: '记不下了：不再读那块盘来确认，说明白。', el: <TasksStory data={{ ...tasksIdle, unread: unreadTooMany }} /> },
    { id: 'task-waiting-together', title: '要几个存储位置一起上线才能删', desc: '外置盘上线还不够、要和网盘一起上线的，两边都列出并说明；没有只等一个的，就没有“不等了”。', el: <TasksStory data={{ ...tasksIdle, waiting: [waitingTogether, { ...waitingOnlyTogether, locationId: 'cloud', location: '网盘', others: [waitingUsb.location] }] }} /> },
    { id: 'task-loss', title: '检查发现丢失', desc: '5 份副本有问题：3 份已自动修复（隔离）；另外 2 个 object 没有好副本，已丢失，记录不动。副本的结论和 object 的结论分开写，并列出受影响的文件。', el: <TasksStory data={tasksLoss} /> },
    { id: 'task-paused', title: '一个存储位置大量丢失，自动修复暂停', desc: '网盘一次丢了 12,480 份副本，多半是路径、挂载或账号出了问题：暂停对它的自动修复，这些副本不隔离，提示用户先检查、修好后重新检查；确认真的丢了再点“继续修复”。一次丢失至少 10 份、并且不少于这个存储位置这次核对的副本的 5% 算大量。', el: <TasksStory data={tasksPaused} /> },
    { id: 'task-recovered', title: '元数据库刚恢复，检查还没做完', desc: '恢复后保护：做完之前不删除任何文件、不移除任何副本；检查正在进行时不显示“现在检查”。', el: <TasksStory data={{ ...tasksRecovered, checking: true, running: tasksChecking.running }} /> },
    { id: 'task-recovered-waiting', title: '恢复之后有存储位置没查全', desc: '保护还在，写出在等哪些存储位置；可以再检查，或者确认之后解除。', el: <TasksStory data={tasksRecoveredWaiting} /> },
    { id: 'dlg-lift-hold', title: '确认解除恢复后保护', desc: '说明解除之后的后果。', bare: true, el: <ReleaseRecoveryHoldDialog missing={['usb-a', 'archive']} onCancel={noop} onConfirm={noop} /> },
    { id: 'task-paused-corrupt-only', title: '自动修复暂停着，只剩损坏的副本', desc: '暂停时丢失的副本后来都没有记录了（比如文件被删除），暂停的存储位置上只剩暂缓修复的损坏副本：不再说“一次丢失了 0 份”，说明为什么还暂停着、怎样解除。', el: <TasksStory data={tasksPausedCorruptOnly} /> },
    { id: 'task-boost', title: '加速模式已开', desc: '延迟落盘，显示未落盘数据和窗口。', el: <TasksStory data={tasksBoosted} /> },
    { id: 'task-periodic-soon', title: '下一轮定期检查马上就到', desc: '不满一分钟的写“不到 1 分钟后”，前面不加“约”。', el: <TasksStory data={{ ...tasksBackend, periodic: { ...periodicRunning, running: undefined, nextAt: NOW + 30_000 } }} /> },
    { id: 'task-periodic-running', title: '一轮定期检查正在进行', desc: '定期检查的卡片说这一轮正在核对、下一轮在它结束之后，不说“已经到期”，也不把它正在读的当成下一轮要读的。', el: <TasksStory data={{ ...tasksBackend, running: [...(tasksBackend.running ?? []), { id: '12', name: '定期检查', desc: '服务按轮核对最后核对时间早于周期的副本，做完自动修复', percent: 36, state: '已核对 840 / 2,310 份副本', paused: false, cancellable: true }], periodic: periodicRunning }} /> },
    { id: 'task-running-check', title: '手动开始的检查做到一半', desc: '点了“检查”：它在后台跑，“后台任务”里有进度，可以取消（取消的检查不算“上次检查”）；“检查”按钮照常能点，再点会排在它后面。', el: <TasksStory data={tasksChecking} /> },
    { id: 'task-merging', title: '正在合并段文件', desc: '进度按腾出的空间算；能暂停、限速、取消。', el: <TasksStory data={tasksMerging} /> },
    { id: 'task-paused-limited', title: '暂停和限速', desc: '调和暂停着（停在两份之间，点“继续”接着做），检查限速 20 MiB/s；回收只删东西，没有“限速”。全部暂停时按钮变成“全部继续”。', el: <TasksStory data={tasksPausedLimited} /> },
    { id: 'task-queued', title: '手动开始的任务在排队', desc: '检查在跑时又点了“检查”、又继续修复网盘：同组的任务同时只跑一个，它们排在后面，等它结束按先后开始，排着时可以取消；“检查”已经排着，按钮显示已排队（再点也只是并进那一次）。', el: <TasksStory data={tasksQueued} queuedActions={['check']} /> },
    { id: 'task-backend', title: '现在的后端：检查发现丢失', desc: '后端现在给得出的样子：手动开始的和服务自己发起的任务都列出，有进度、能取消，没在做的说下次什么时候做；检查做完自动修复（隔离了 2 份），一个 object 没有好副本，受影响的文件给不出；回收预览、加速模式、孤儿检查标“未实现”。没有被隔离的副本时不显示那一块。', el: <TasksStory data={tasksBackend} /> },
    { id: 'task-backend-quarantined', title: '现在的后端：被隔离的副本很多', desc: '上次检查隔离了 2 份。被隔离的副本有 245 份，接口只给最晚隔离的一部分，卡片的合计、“要删除后才能补”的份数和“还有几份没有列出”按全部算；“全部删除”删全部。有一份没有文件指向它。', el: <TasksStory data={tasksBackendQuarantined} /> },
    { id: 'task-periodic-off', title: '定期检查关掉了', desc: '整个文件系统设成了不定期检查：说明没有另设周期的存储位置都不查、冷数据坏了不会被发现；上一轮（关掉之前）发现一个 object 没有好副本，照实写出来，还有一份没有隔离。', el: <TasksStory data={{ ...tasksIdle, periodic: periodicOff }} /> },
    { id: 'task-never-checked', title: '现在的后端：还没有检查过', desc: '没有做完过一次检查时不显示数字。', el: <TasksStory data={tasksNeverChecked} /> },
  ],
} satisfies StoryGroup
