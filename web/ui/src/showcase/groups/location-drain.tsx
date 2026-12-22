import { oldDisk, oldDiskDrained, oldDiskNamed, ssd } from '../../fixtures/locations'
import { computing, drainNamed, drainNoFallback, drainOffline, drainPartly, drainWithFallback, failed, previewNothing, queued, ready, stopped } from '../../fixtures/locationPreview'
import { DrainDialog } from '../../views/LocationDialogs'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

/** 还没有排空的旧盘，和排空对话框里的几个操作。 */
const drainable = { ...oldDisk, desired: 'enabled' as const }
const drainOps = { onFallback: noop, onOpenPolicy: noop, onCancel: noop, onConfirm: noop, onAgain: noop, onStop: noop }

export default {
  id: 'location-drain',
  title: '存储位置 · 排空',
  order: 110,
  stories: [
    { id: 'dlg-drain', title: '排空（有一部分搬不走）', desc: '说清搬到哪里、哪些搬不走、为什么、怎么办；仍可以开始：能搬的先搬，排空保持未完成。没有设置备用存储位置，不问用不用。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly)} fallback={null} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-fallback', title: '排空（一部分放到备用存储位置）', desc: '设置了备用存储位置 media=ssd：默认勾上，另一块机械硬盘离线时，保底份数需要的那部分先放到内置 SSD 上，排空能完成。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainWithFallback)} fallback="media=ssd" fallbackMatched={[ssd.name]} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-fallback-off', title: '排空（这次不用备用存储位置）', desc: '取消勾选后重新预览：说明这部分会留在这里。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainNoFallback)} fallback="media=ssd" fallbackMatched={[ssd.name]} allowFallback={false} {...drainOps} /> },
    { id: 'dlg-drain-computing', title: '排空：正在算', desc: '副本很多时要算几秒：显示进度，可以不等了；这时还不能开始。', bare: true, el: <DrainDialog l={drainable} preview={computing} fallback="media=ssd" fallbackMatched={[ssd.name]} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-queued', title: '排空：在排队', desc: '一次只算一个预览，前一个没算完时排队。', bare: true, el: <DrainDialog l={drainable} preview={queued} fallback={null} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-failed', title: '排空：没算出来', desc: '说明原因，可以重新算，也可以直接开始。', bare: true, el: <DrainDialog l={drainable} preview={failed} fallback={null} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-stopped', title: '排空：用户不等了', desc: '没有算完也可以开始，也可以重新算。', bare: true, el: <DrainDialog l={drainable} preview={stopped} fallback={null} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-stale', title: '排空：算好之后情况变了', desc: '有别的存储位置离线、上线或改了设置：说明数字可能不对，可以重新算。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly, true)} fallback={null} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-offline', title: '排空（它离线着）', desc: '照样可以开始，先说明只有这里有的数据要等它上线之后才搬得走。', bare: true, el: <DrainDialog l={{ ...drainable, observed: 'offline' }} preview={ready(drainOffline)} fallback={null} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-ask-none', title: '排空（备用存储位置没有符合的）', desc: '设置了备用存储位置 media=ssd，但现在没有符合的存储位置：照样问，勾着时提醒这样的副本放不下、排空不会完成。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly)} fallback="media=ssd" fallbackMatched={[]} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-policy-loading', title: '排空：还在读放置策略', desc: '还不知道要不要问用不用备用存储位置：预览照常显示，这时还不能开始。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly)} fallback={null} policyLoading allowFallback {...drainOps} /> },
    { id: 'dlg-drain-policy-unknown', title: '排空（读不到放置策略）', desc: '不知道有没有设置备用存储位置：照样问（默认勾上），并说明读不到；设置了时按勾选做。', bare: true, el: <DrainDialog l={drainable} preview={ready(drainPartly)} fallback={null} policyError="连不上常驻进程" allowFallback {...drainOps} /> },
    { id: 'dlg-drain-named', title: '排空（设置点名了它）', desc: '有副本要求和备用存储位置点名它：说是哪些、怎样会让排空完不成，有去放置策略页的按钮。', bare: true, el: <DrainDialog l={{ ...drainable, namedBy: oldDiskNamed.namedBy }} preview={ready(drainNamed)} fallback={null} allowFallback {...drainOps} /> },
    { id: 'dlg-drain-empty', title: '排空（这里没有副本）', desc: '没有要搬的，一句话说完；不问用不用备用存储位置。', bare: true, el: <DrainDialog l={{ ...oldDiskDrained, desired: 'enabled' }} preview={ready(previewNothing)} fallback="media=ssd" fallbackMatched={[ssd.name]} allowFallback {...drainOps} /> },
  ],
} satisfies StoryGroup
