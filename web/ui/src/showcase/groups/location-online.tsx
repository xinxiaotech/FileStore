import { NoAnswer } from '../../api'
import { cloud, healthy, seagate, wd8t } from '../../fixtures/locations'
import { NeedsActionDialog, OnlineRejectedDialog, TakeOfflineDialog } from '../../views/LocationDialogs'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

const GiB = 1024 ** 3
/** WD-8T 上的唯一副本：下线前的检查列出的。 */
const wd8tOnly = [{ what: '/照片/2024/原片/…', fileCount: 611, bytes: 4.17 * GiB }, { what: '/照片/2024/IMG_2043.CR3', fileCount: 1, bytes: 30.2 * 1024 ** 2 }]

export default {
  id: 'location-online',
  title: '存储位置 · 上线与下线',
  order: 100,
  stories: [
    { id: 'dlg-action', title: '需要处理（网盘重新登录）', desc: '', bare: true, el: <NeedsActionDialog l={cloud} onAuth={noop} onScan={noop} onLater={noop} onCheck={noop} /> },
    { id: 'dlg-reject', title: '上线被拒绝', desc: '身份标记不符：读到的是这个文件系统里另一个存储位置的标记。', bare: true, el: <OnlineRejectedDialog expected={{ name: wd8t.name, id: wd8t.id }} actual={{ name: seagate.name, id: seagate.id }} dir="/mnt/wd8t" autoBack onClose={noop} onRetry={noop} /> },
    { id: 'dlg-reject-unknown', title: '上线被拒绝（不认识的盘）', desc: '读到的标记不属于这个文件系统里的任何存储位置；驱动没有目录这一项时不显示目录；它是用户自己下线的，不会自动上线。', bare: true, el: <OnlineRejectedDialog expected={{ name: wd8t.name, id: wd8t.id }} actual={{ id: '2b7d…c04f' }} onClose={noop} onRetry={noop} /> },
    { id: 'dlg-offline', title: '下线前的检查（有唯一副本）', desc: '列出下线后读不到的数据，确认后才能继续。', bare: true, el: <TakeOfflineDialog l={wd8t} affected={wd8tOnly} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-offline-failed', title: '下线：没有收到回应', desc: '对话框留着；不说没有做成，因为可能已经做了。', bare: true, el: <TakeOfflineDialog l={{ ...wd8t, onlyCopyBytes: 0 }} affected={[]} error={new NoAnswer().message} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-offline-ago', title: '下线前的检查（数字是几分钟前的）', desc: '副本很多、还没重新数完：说明是什么时候数的。', bare: true, el: <TakeOfflineDialog l={healthy[1]} affected={[]} countedAgo="3 分钟前" onRecount={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-offline-counting', title: '下线前的检查（正在统计）', desc: '副本很多：打开时现数，数完之前不显示旧的数；下线随时可以撤回，勾选后可以不等。', bare: true, el: <TakeOfflineDialog l={healthy[1]} uncounted={{ at: 'counting' }} onRecount={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-offline-uncounted', title: '下线前的检查（没有数出来）', desc: '说明原因，可以重新统计；勾选后照样可以下线。', bare: true, el: <TakeOfflineDialog l={healthy[1]} uncounted={{ at: 'failed', error: '数不出存储位置上有多少副本：元数据库读不出来，或者服务正在停止' }} onRecount={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-offline-safe', title: '下线前的检查（没有风险）', desc: '', bare: true, el: <TakeOfflineDialog l={healthy[1]} affected={[]} onCancel={noop} onConfirm={noop} /> },
  ],
} satisfies StoryGroup
