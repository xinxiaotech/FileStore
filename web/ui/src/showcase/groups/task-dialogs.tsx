import { tasksBusy, tasksLoss } from '../../fixtures/tasks'
import { summarize } from '../../model/tasks'
import { DeleteQuarantinedDialog, PeriodicCheckDialog, TaskLimitDialog } from '../../views/TasksView'
import { DeleteNowDialog } from '../../views/PendingDelete'
import { waitingTogether, waitingUsb } from '../../fixtures/waiting'
import { DeleteWaitingDialog } from '../../views/WaitingView'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

export default {
  id: 'task-dialogs',
  title: '任务与维护 · 对话框',
  order: 150,
  stories: [
    { id: 'dlg-task-limit', title: '给一种任务限速', desc: '不限速或每秒最多几 MiB；说明限速按任务种类记在文件系统的设置里，以后的同种任务也按它，前台的读写不受限。', bare: true, el: <TaskLimitDialog kindName="完整性检查" limit={20 * 1024 * 1024} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-task-limit-reconcile', title: '给调和限速', desc: '调和的限速对常驻进程发起的调和和手动开始的重新规划都起作用，名字说清楚。', bare: true, el: <TaskLimitDialog kindName="调和和重新规划" limit={20 * 1024 * 1024} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-periodic', title: '设置定期检查（文件系统级）', desc: '用内置默认、每几天、不定期检查三选一；说明开销。', bare: true, el: <PeriodicCheckDialog setting={null} builtin={30 * 24 * 3600_000} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-periodic-off', title: '设置定期检查：不定期检查、保存失败', desc: '选了不定期检查时说明后果；保存没成功时原因留在对话框里。', bare: true, el: <PeriodicCheckDialog setting="off" builtin={30 * 24 * 3600_000} error="保存没有成功：周期至少 1 天（两轮定期检查之间本来就至少隔一天）" onCancel={noop} onSave={noop} /> },
    { id: 'dlg-delete-quarantined', title: '删除被隔离的副本', desc: '任务页里选中被隔离的副本后点删除。说明删了找不回来；丢失的副本只删记录，删后放回不会自动认回；只能补在原处的会在删除后补一份。', bare: true, el: <DeleteQuarantinedDialog summary={summarize(tasksBusy.quarantined.concat(tasksLoss.quarantined.slice(2)))} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-delete-waiting', title: '不等存储位置上线，直接删', desc: '两类分别勾选，默认只勾到期的缓存副本；删完后多少文件只剩那个存储位置上的副本，随勾选变；已经坏了的引导去移除它。', bare: true, el: <DeleteWaitingDialog w={waitingUsb} onCancel={noop} onConfirm={noop} onForceRemove={noop} /> },
    { id: 'dlg-delete-waiting-changed', title: '不等了：这期间变了', desc: '确认时等着的已经不是看到的那一批：什么都不删，换成现在的请用户重新看。没有的那一类不能勾。', bare: true, el: <DeleteWaitingDialog w={waitingTogether} error="这期间等着的副本变了，什么都没有删。上面已经换成现在的，请重新看过再决定。" onCancel={noop} onConfirm={noop} onForceRemove={noop} /> },
    { id: 'dlg-delete-now', title: '现在就删旧数据', desc: '不等宽限期：说清正在读它们的程序可能读到错误，和不影响什么。', bare: true, el: <DeleteNowDialog location="旧盘 sdb1" count={7_420} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-delete-now-failed', title: '现在就删：没能开始', desc: '原因留在对话框里。', bare: true, el: <DeleteNowDialog count={2_926} error="没能开始：恢复保护期间不删除任何文件：检查做完、保护解除之后再删" onCancel={noop} onConfirm={noop} /> },
  ],
} satisfies StoryGroup
