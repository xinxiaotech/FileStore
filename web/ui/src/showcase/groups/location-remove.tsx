import { healthy, oldDiskDrained, oldDiskStuck, wd8t } from '../../fixtures/locations'
import { computing, failed, ready, removeLosing, removeOthers, removeSafe, removeSettingsUnreadable, removeUnreadable, removeWorse, stopped } from '../../fixtures/locationPreview'
import { ForceRemoveDialog, RemoveDialog } from '../../views/LocationDialogs'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

export default {
  id: 'location-remove',
  title: '存储位置 · 移除',
  order: 120,
  stories: [
    { id: 'dlg-remove', title: '移除（已排空）', desc: '', bare: true, el: <RemoveDialog l={oldDiskDrained} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-remove-waiting', title: '移除（还有旧数据等待删除）', desc: '排空刚完成时，搬走的旧文件还在等宽限期，这时还不能移除，说明原因。', bare: true, el: <RemoveDialog l={oldDiskDrained} pendingDeleteCount={12_580} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-remove-stuck', title: '移除（旧数据删不掉）', desc: '等下去也删不完：说明原因、多久了、怎么办。', bare: true, el: <RemoveDialog l={oldDiskStuck} pendingDeleteCount={36} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-remove-quarantined', title: '移除（还有被隔离的副本）', desc: '已经排空，这里还有检查时隔离的副本：它们不挡移除，对话框先说明有几份，移除时记录丢掉、文件留在存储位置里。', bare: true, el: <RemoveDialog l={{ ...oldDiskDrained, quarantinedCount: 3 }} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-remove-counting', title: '移除（正在统计）', desc: '副本很多：打开时现数，数完才能移除，因为移除会丢掉被隔离的副本的记录。', bare: true, el: <RemoveDialog l={oldDiskDrained} uncounted={{ at: 'counting' }} onRecount={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-remove-uncounted', title: '移除（没有数出来）', desc: '说明原因，重新统计之后才能移除。', bare: true, el: <RemoveDialog l={oldDiskDrained} uncounted={{ at: 'failed', error: '数不出存储位置上有多少副本：元数据库读不出来，或者服务正在停止' }} onRecount={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-remove-left', title: '移除（现数出来还有副本）', desc: '页面上的数是旧的、这里其实还有副本：说明有几份，不能移除。', bare: true, el: <RemoveDialog l={{ ...oldDiskDrained, objectCount: 214 }} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-remove-named', title: '移除（还被点名）', desc: '已经排空，但有副本要求和备用存储位置点名它：列出是哪些，先改掉才能移除。', bare: true, el: <RemoveDialog l={{ ...oldDiskDrained, namedBy: ['副本要求 归档（第 3 条 · 持久副本要求）', '备用存储位置'] }} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force', title: '强制移除（会丢失数据）', desc: '先说会永久读不到多少，列出其中一些文件（最多 20 个）；要输入名称并再确认一次，避免被随手点掉。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeLosing)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-safe', title: '强制移除（没有数据读不到）', desc: '没有排空就移除，但这里的数据别处都有：只要输入名称。', bare: true, el: <ForceRemoveDialog l={healthy[1]} preview={ready(removeSafe)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-unreadable', title: '强制移除（要等别的存储位置上线、只剩被隔离的副本）', desc: '这两种不算丢失，分开说；同样要再确认一次。', bare: true, el: <ForceRemoveDialog l={{ ...healthy[1], quarantinedCount: 2 }} preview={ready(removeUnreadable)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-worse', title: '强制移除：确认之后变多了，没有移除', desc: '服务端按移除那一刻重新数，会读不到的和确认过的不一样就拒绝：说从多少变成多少，看过新的数字、重新勾选再确认。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeWorse)} refused={{ error: '', lost: removeLosing.lost.count, unreadable: 0, quarantinedOnly: 0 }} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-others', title: '强制移除：确认之后换了一些数据，没有移除', desc: '个数和确认时一样，但不是同一些数据：照服务端说的原因说明，看过现在的清单、重新勾选再确认。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeOthers)} refused={{ error: '预览之后情况变了（例如这里有了新的数据，或者别的存储位置离线了），会读不到的和确认过的不是同一些：现在是 1224 个 object 丢失、0 个要等别的存储位置上线才读得到、0 个不能再从这里被隔离的副本恢复。重新预览再决定', lost: removeLosing.lost.count, unreadable: 0, quarantinedOnly: 0 }} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-refused', title: '强制移除：别的原因没有移除', desc: '照服务端给的原因说。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeLosing)} refused={{ error: '元数据库正忙', lost: removeLosing.lost.count, unreadable: 0, quarantinedOnly: 0 }} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-computing', title: '强制移除：正在算', desc: '算出来之前不能移除。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={computing} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-stopped', title: '强制移除：用户不等了', desc: '说不出会读不到什么，不能移除，只能重新算。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={stopped} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-failed', title: '强制移除：没算出来', desc: '说明原因；不能移除，只能重新算。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={failed} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-stale', title: '强制移除：算好之后情况变了', desc: '重新算之前不能移除。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeLosing, true)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-settings', title: '强制移除：放置设置读不懂', desc: '会读不到哪些数据照样说得出，说不出别处要补多少；仍可以移除。', bare: true, el: <ForceRemoveDialog l={wd8t} preview={ready(removeSettingsUnreadable)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-named', title: '强制移除（还被点名）', desc: '点名它的设置不挡强制移除，先说明移除之后会怎样。', bare: true, el: <ForceRemoveDialog l={{ ...healthy[1], namedBy: ['副本要求 归档（第 3 条 · 持久副本要求）'] }} preview={ready(removeSafe)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-force-named-fallback', title: '强制移除（只有备用存储位置点名它）', desc: '没有条目点名它，不说条目未达成：说明备用存储位置少了它会怎样。', bare: true, el: <ForceRemoveDialog l={{ ...healthy[1], namedBy: ['备用存储位置'] }} preview={ready(removeSafe)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  ],
} satisfies StoryGroup
