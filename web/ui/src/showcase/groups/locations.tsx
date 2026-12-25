import { useState } from 'react'
import { daemonNoWebdav } from '../../fixtures/shell'
import { cloud, healthy, mixed, none, NOW, oldDisk, oldDiskDeleting, oldDiskDrained, oldDiskHeld, oldDiskNamed, oldDiskStuck, oldDiskUnplaced, oldDiskWaiting, readOnly, sameDisk, seagate, segments, segmentsCases, segmentsDamaged, segmentsMany, segmentsMerging, segmentsNoSpace, ssdFallback, wd8t, withFallback } from '../../fixtures/locations'
import { ACTION_LABEL, type LocationInfo } from '../../model/location'
import { waitingUsb } from '../../fixtures/waiting'
import type { WaitingAt } from '../../model/waiting'
import type { DaemonInfo, PageId } from '../../model/shell'
import { LocationsView } from '../../views/LocationsView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

function LocationsStory({ locations, waiting, first, badges = { locations: 3, tasks: 1 }, daemon: dm }: { locations: LocationInfo[]; waiting?: WaitingAt[]; first?: string; badges?: Partial<Record<PageId, number>>; daemon?: DaemonInfo }) {
  const [sel, setSel] = useState(first)
  const [last, setLast] = useState('')
  return (
    <Framed active="locations" badges={badges} daemon={dm} last={last}>
      <LocationsView
        locations={locations}
        selectedId={sel}
        now={NOW}
        onSelect={setSel}
        onAction={(a, l) => setLast(`${ACTION_LABEL[a]}：${l.name}`)}
        onAdd={() => setLast('添加存储位置')}
        onOpenRequirement={(name) => setLast(`到放置策略页，选中副本要求“${name}”`)}
        onOpenPolicy={() => setLast('到放置策略页')}
        onOpenSegments={(l) => setLast(`到“${l.name}”的段文件页`)}
        waiting={waiting}
        graceMs={5 * 60_000}
        onDeleteNow={(l) => setLast(`现在就删：${l.name}`)}
        onDeleteWaiting={(w) => setLast(`不等 ${w.location} 了，直接删`)}
      />
    </Framed>
  )
}

export default {
  id: 'locations',
  title: '存储位置',
  order: 70,
  stories: [
    { id: 'loc-mixed', title: '各种状态都有', desc: '离线、需要处理、排空中、待启用、触到保留空间；选中的是离线的盘。', el: <LocationsStory locations={mixed} first={wd8t.id} /> },
    { id: 'loc-waiting', title: '有副本在等它上线才能删', desc: '外置盘离线：到期的缓存副本和多余的副本要先确认它上面的那份完好才删，所以先留着，写出份数、大小、占着哪里、涉及哪些文件；上线之后自动删，也可以不等。', el: <LocationsStory locations={mixed} first={wd8t.id} waiting={[waitingUsb]} /> },
    { id: 'loc-offline-reachable', title: '意外离线后又能访问了', desc: '系统探测时读到了它自己的身份标记：观察状态仍是离线，旁边写着约多久后自动上线，详情里说明不想等就点“上线”。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, autoBack: { waitMs: 10_000, inMs: 8000 } } : l))} first={wd8t.id} /> },
    { id: 'loc-back-failed', title: '自动上线失败', desc: '又能访问了，但接入不了：旁边和详情里说明上次为什么失败、约多久后再试。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, notAttached: 'failed', autoBack: { waitMs: 40_000, inMs: 35_000, failed: '存储位置是只读的' }, since: undefined, lastError: '存储位置是只读的', lastErrorAt: undefined } : l))} first={wd8t.id} /> },
    { id: 'loc-back-failed-gone', title: '自动上线失败，又访问不到了', desc: '仍然说上次为什么失败，和能访问之后多久再试。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, notAttached: 'failed', autoBack: { waitMs: 40_000, inMs: null, failed: '存储位置是只读的' }, since: undefined, lastError: '存储位置是只读的', lastErrorAt: undefined } : l))} first={wd8t.id} /> },
    { id: 'loc-back-stuck', title: '自动接入一直没有回应', desc: '接入卡在没有回应的盘或网络里：说还没有回应、检查连接，不一直说马上恢复。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, notAttached: 'failed', autoBack: { waitMs: 10_000, inMs: 0, stuck: true }, since: undefined, lastErrorAt: undefined } : l))} first={wd8t.id} /> },
    { id: 'loc-offline-flapping', title: '接连离线了几次，要多等一会儿', desc: '刚恢复不久又离线的（接触不良、网络抖动），要能访问得更久才自动上线：说明这回要多久。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, autoBack: { waitMs: 160_000, inMs: null } } : l))} first={wd8t.id} /> },
    { id: 'loc-offline-manual', title: '关了自动上线，又能访问了', desc: '关掉了离线后自动上线：旁边写着等你上线，详情里说明点“上线”恢复使用；设置那里写明是关。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, autoOnline: false, autoBack: undefined } : l))} first={wd8t.id} /> },
    { id: 'loc-confirming', title: '正在确认是不是离线了', desc: '接连访问不到，正在读身份标记确认，要几秒钟：这期间不读写它，不说离线，也不用上线。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, observed: 'confirming', since: undefined } : l))} first={wd8t.id} /> },
    { id: 'loc-offline-read-only', title: '只读的意外离线了', desc: '先说它离线了、怎样恢复，再说恢复之后仍然是只读；不说“已有数据照常可读”。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, desired: 'read-only' } : l))} first={wd8t.id} /> },
    { id: 'loc-offline-draining', title: '排空中的意外离线了', desc: '先说它离线了、怎样恢复，再说只有这里有的数据要等它恢复之后才搬得走。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? { ...l, observed: 'offline', autoBack: wd8t.autoBack, since: wd8t.since, free: null, tasks: [], lastError: wd8t.lastError, lastErrorAt: wd8t.lastErrorAt } : l))} first={oldDisk.id} /> },
    { id: 'loc-not-attached', title: '没有接入，也没有出错', desc: '下线之后只把期望状态改回了启用（例如用命令行）：没有东西丢失，不说“意外离线”，说明点“上线”开始使用。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, notAttached: 'never-tried', autoBack: undefined, since: undefined, lastError: null, lastErrorAt: undefined } : l))} first={wd8t.id} /> },
    { id: 'loc-attach-failed', title: '没有接入成功', desc: '启动时或上次上线时没有接入成功：指到最近的错误，说明接回之后会自动上线。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, notAttached: 'failed', since: undefined, lastError: '没有身份标记，可能没有挂载', lastErrorAt: undefined } : l))} first={wd8t.id} /> },
    { id: 'loc-taken-offline', title: '下线（之前是只读）', desc: '用户自己下线的：说明怎样上线，上线后回到下线之前的只读。', el: <LocationsStory locations={mixed.map((l) => (l.id === seagate.id ? { ...l, desired: 'offline', observed: 'offline', resumeDesired: 'read-only', free: null } : l))} first={seagate.id} /> },
    { id: 'loc-reserve-share-unknown', title: '按比例保留、总空间不知道', desc: '离线的盘自己设了“总空间的 5%”：总空间不知道，比例暂按 0 算，照实说，不写成“不保留”。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, total: null, free: null, reserve: null, reserveFrom: 'location', reserveSetting: { size: { value: null, unit: 'GiB' }, percent: 5 }, reserveShareUnknown: true } : l))} first={wd8t.id} /> },
    { id: 'loc-draining', title: '排空中', desc: '有进度；可以取消排空。', el: <LocationsStory locations={mixed} first={oldDisk.id} /> },
    { id: 'loc-draining-held', title: '排空中（没有允许用备用存储位置）', desc: '排空时没勾“放到备用存储位置”：能搬的都搬走了，保底份数需要、别处放不下的 2,140 份留在这里，进度下面说明原因和怎样让排空完成。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskHeld : l))} first={oldDisk.id} /> },
    { id: 'loc-draining-unplaced', title: '排空中（别处放不下）', desc: '要放到 Seagate 以外的机械硬盘，现在只有离线的 WD-8T：能搬的都搬走了，剩下的 1,870 份留在这里，保底份数不缺它们，不放到备用存储位置；进度下面说明原因和怎样让排空接着进行。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskUnplaced : l))} first={oldDisk.id} /> },
    { id: 'loc-draining-named', title: '排空中（设置点名了它）', desc: '第 3 条绑定的持久副本要求只点名了这块盘：剩下的副本没有别的地方可放，说明是哪个设置、改掉它排空才能完成，有去放置策略页的按钮，不让人以为只能强制移除。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskNamed : l))} first={oldDisk.id} /> },
    { id: 'loc-draining-waiting', title: '排空中（等别的存储位置上线）', desc: '别处的份数够了，但其中一份在离线的 WD-8T 上：它上线之前这里的 1,870 份先留着，进度里说在等哪个存储位置。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskWaiting : l))} first={oldDisk.id} /> },
    { id: 'loc-drained-deleting', title: '排空完成，旧数据还没删', desc: '搬走的副本还在宽限期里，空间没有腾出来：写明多少、最早什么时候删，可以选现在就删；删完才能移除。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskDeleting : l))} first={oldDisk.id} /> },
    { id: 'loc-delete-stuck', title: '有的旧数据删不掉', desc: '驱动接连说删不成：写明原因、多久了、可以做什么，和命令行是同一句；偶尔一次不说。普通的移除会一直等，所以也给出强制移除。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskStuck : l))} first={oldDisk.id} /> },
    { id: 'loc-drained', title: '排空完成', desc: '这里没有副本了：移除成为主要操作。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? oldDiskDrained : l))} first={oldDisk.id} /> },
    { id: 'loc-drained-named', title: '排空完成（还被点名）', desc: '这里没有副本了，但还有设置点名它，不能普通移除：先说要改掉哪些。', el: <LocationsStory locations={mixed.map((l) => (l.id === oldDisk.id ? { ...oldDiskDrained, namedBy: oldDiskNamed.namedBy } : l))} first={oldDisk.id} /> },
    { id: 'loc-fallback', title: '上面有备用副本', desc: '设置了备用存储位置 media=ssd，外置盘 WD-8T 离线这 3 天写入的第二份临时放在内置 SSD 上：详情里写出份数和大小，持久副本补齐之后淘汰。没有备用副本的存储位置不显示这一项。', el: <LocationsStory locations={withFallback} first={ssdFallback.id} /> },
    { id: 'loc-cloud', title: '需要处理（网盘登录过期）', desc: '网盘自己把定期检查设成了每 90 天（读要花流量）。', el: <LocationsStory locations={mixed} first={cloud.id} /> },
    { id: 'loc-check-off', title: '不定期检查', desc: '外置盘 Seagate-4T 自己设成不定期检查：详情里写明这里的冷数据坏了不会被发现。', el: <LocationsStory locations={mixed.map((l) => (l.id === seagate.id ? { ...l, checkEvery: 'off', checkEveryFrom: 'location', checkEverySetting: 'off' } : l))} first={seagate.id} /> },
    { id: 'loc-counted-ago', title: '份数和大小是几分钟前数的', desc: '副本很多时不是每次都重新数；旧得超过一分钟就说出来，不当成现在的。', el: <LocationsStory locations={healthy.map((l) => ({ ...l, countedAt: NOW - 3 * 60_000 }))} first={healthy[1].id} badges={{}} /> },
    { id: 'loc-healthy', title: '全部正常', desc: '没有任何需要处理的事。', el: <LocationsStory locations={healthy} first={healthy[1].id} badges={{}} /> },
    { id: 'loc-same-disk', title: '几个存储位置在同一块盘上', desc: '各写自己存了多少；“其他占用”和“还剩”说的是整块盘，写明和谁在同一块盘上。驱动给不出剩余空间的照实说。', el: <LocationsStory locations={sameDisk} first={sameDisk[0].id} badges={{}} /> },
    { id: 'loc-offline-old-numbers', title: '离线，带着离线之前的数', desc: '拔掉之前查到过还剩多少：离线之后不当成现在的，只写这里存了多少（记录里的，仍然准）和总共多大，不画“其他占用”。', el: <LocationsStory locations={mixed.map((l) => (l.id === wd8t.id ? { ...l, free: 5.1 * 1024 ** 4 } : l))} first={wd8t.id} /> },
    { id: 'loc-other-use', title: '“其他占用”里有被隔离的副本', desc: '被隔离的副本不算这里存的，文件还占着地方：说明里写出有几份。', el: <LocationsStory locations={healthy.map((l) => (l.id === healthy[1].id ? { ...l, quarantinedCount: 12 } : l))} first={healthy[1].id} badges={{}} /> },
    { id: 'loc-merge', title: '段文件：删掉了、还占着', desc: '删掉的单独一段，不算“其他占用”；说明要占到一半才自己合并，可以现在就合并。别的驱动没有这一段。', el: <LocationsStory locations={[segments, ...healthy]} first={segments.id} badges={{}} /> },
    { id: 'loc-merging', title: '段文件：正在合并', desc: '写进度，暂停、限速、取消在任务页。', el: <LocationsStory locations={[segmentsMerging, ...healthy]} first={segmentsMerging.id} badges={{ tasks: 1 }} /> },
    { id: 'loc-merge-no-space', title: '段文件：没有空间合并', desc: '写原因和要先腾出多少；保留空间写明是合并要用的。', el: <LocationsStory locations={[segmentsNoSpace, ...healthy]} first={segmentsNoSpace.id} badges={{}} /> },
    ...segmentsCases.map(([id, l]) => ({ id: `loc-merge-${id}`, title: `段文件：${l.name}`, desc: '写明现在是哪种情形、什么时候腾出来，和命令行说的是同一句。', el: <LocationsStory locations={[l, ...healthy]} first={l.id} badges={{}} /> })),
    { id: 'loc-segments-damaged', title: '段文件：有坏的', desc: '列表里和详情里都说有几个段文件有坏的地方，去段文件页看是哪几个。', el: <LocationsStory locations={[segmentsDamaged, ...healthy]} first={segmentsDamaged.id} badges={{}} /> },
    { id: 'loc-many-objects', title: '段文件：几百万个 object', desc: '超过五百万个时说明大约占多少内存；没有要合并的就不说合并。', el: <LocationsStory locations={[segmentsMany, ...healthy]} first={segmentsMany.id} badges={{}} /> },
    { id: 'loc-readonly', title: '只读与降级', desc: '期望只读、设备本身只读、访问变慢。', el: <LocationsStory locations={readOnly} first={readOnly[2].id} /> },
    { id: 'loc-empty', title: '还没有任何存储位置', desc: '刚创建的文件系统。', el: <LocationsStory locations={none} badges={{}} daemon={daemonNoWebdav} /> },
  ],
} satisfies StoryGroup
