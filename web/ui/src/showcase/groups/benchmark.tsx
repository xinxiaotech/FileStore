import { hddSpeed, healthy, NOW, seagate, withSpeed } from '../../fixtures/locations'
import type { BenchmarkInfo } from '../../model/benchmark'
import { LocationsView } from '../../views/LocationsView'
import { BenchmarkDialog } from '../../views/Benchmark'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

const MiB = 1024 ** 2
const running = { id: 7, queued: false, done: 5, total: 12, paused: false, cancelling: false }

function Detail({ speed }: { speed: Partial<BenchmarkInfo> }) {
  return (
    <Framed active="locations" last="">
      <LocationsView locations={healthy.map((l) => (l.id === seagate.id ? withSpeed(l, speed) : l))} selectedId={seagate.id} now={NOW} onSelect={noop} onAction={noop} onAdd={noop} onOpenRequirement={noop} graceMs={5 * 60_000} onDeleteNow={noop} onDeleteWaiting={noop} onOpenPolicy={noop} onOpenSegments={noop} />
    </Framed>
  )
}

export default {
  id: 'benchmark',
  title: '存储位置 · 测速',
  order: 105,
  stories: [
    { id: 'benchmark-never', title: '没有测过', desc: '详情右边的“测速”：说明会写多少、要多久，点了就开始。', el: <Detail speed={{}} /> },
    { id: 'benchmark-running', title: '正在测', desc: '有进度，可以取消；上次的结果还在。', el: <Detail speed={{ last: hddSpeed, running }} /> },
    { id: 'benchmark-queued', title: '排在别的后面', desc: '同时只测一个存储位置。', el: <Detail speed={{ running: { ...running, queued: true } }} /> },
    { id: 'benchmark-done', title: '上次测速', desc: '先一句话说适合放什么，再给出范围和时间。', el: <Detail speed={{ last: hddSpeed }} /> },
    { id: 'benchmark-notes', title: '结果要打折扣', desc: '测的时候有别的读写、读的可能来自缓存、没有测完：都照实写。', el: <Detail speed={{ last: { ...hddSpeed, roundCount: 1, smallReadMs: { low: 0.01, high: 0.02 }, notes: ['测的时候有别的读写，结果可能偏低', '读的速度可能来自系统缓存，比盘实际的快', '只测完 1 轮就停下了：空间不够了'] } }} /> },
    { id: 'benchmark-blocked', title: '现在不能测', desc: '说明原因，上次的结果照样看得到。', el: <Detail speed={{ last: hddSpeed, blocked: '空间不够：测速要约 129 MiB，扣掉保留空间只剩 40 MiB' }} /> },
    { id: 'dlg-benchmark-network', title: '开始之前（在网络上）', desc: '先说占用多少流量，确认了才开始；本机的盘不问。', bare: true, el: <BenchmarkDialog l={{ ...seagate, name: '网盘' }} maxBytes={98 * MiB} onCancel={noop} onConfirm={noop} /> },
  ],
} satisfies StoryGroup
