import { useState } from 'react'
import { NOW } from '../../fixtures/locations'
import { type BlobFixture, photoBlobs, videoBlobs } from '../../fixtures/structure'
import { type Scenario, type VerifyFixture, verifyOf } from '../../fixtures/verify'
import { firstWritten } from '../../model/structure'
import type { ColorBy } from '../../views/BlobStructure'
import { FileDetailView } from '../../views/FileDetailView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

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
const why = '记着 8388609 字节，压缩数据里写着 8388608 字节'
const vUndecodable: VerifyFixture = {
  ...vOk,
  run: { ...vOk.run, tiles: vOk.run.tiles.map((t, i) => (i === 0 ? 'problem' : t)), undecodable: [{ tile: 0, objectId: vOk.tile(0).objects[0].id, why }] },
  tile: (i) => {
    const t = vOk.tile(i)
    return i === 0 ? { ...t, objects: t.objects.map((o, n) => (n === 0 ? { ...o, codec: 'zstd', undecodable: why } : o)) } : t
  },
}
const noMaster = '里面的内容是加密的，这台机器上没有它的主密钥（编号 3f9a1c27）：先导入主密钥的备份（key import，或者网页的“加密”页），再上线'
const vUnopened: VerifyFixture = { ...vProblems, run: { ...vProblems.run, problems: vProblems.run.problems.map((p) => (p.quarantined ? p : { ...p, waiting: true, unopened: noMaster })) } }
const vProblemsPaused = verifyOf(pano, { phase: 'done', allOnline: true, faults: panoFaults, paused: true })

/** 文件详情页加核对：格子可以按“能不能读”或“核对状态”着色，左边是核对的控制和结果。 */
function FileVerifyStory({ blob, v, firstTile }: { blob: BlobFixture; v: VerifyFixture; firstTile?: number }) {
  const [tile, setTile] = useState<number | undefined>(firstTile ?? v.run.problems[0]?.tile ?? firstWritten(blob.detail.structure!))
  const [by, setBy] = useState<ColorBy>(v.run.phase === 'idle' ? 'read' : 'verify')
  const [last, setLast] = useState('')
  return (
    <Framed active="files" last={last}>
      <FileDetailView
        detail={v.detail}
        tile={tile == null ? undefined : v.tile(tile)}
        onSelectTile={setTile}
        now={NOW}
        verify={v.run}
        colorBy={by}
        onColorBy={setBy}
        onVerify={(a) => setLast(a === 'start' ? '开始核对' : a === 'cancel' ? '取消核对' : '关闭结果')}
        onBack={() => setLast('返回文件列表')}
        onAction={(a) => setLast(a)}
      />
    </Framed>
  )
}

export default {
  id: 'file-verify',
  title: '文件核对',
  order: 60,
  stories: [
    { id: 'fv-idle', title: '还没开始', desc: '先说明要读出多少份副本、多少字节（有副本在网络上的存储位置时还会提示产生流量，这个文件没有）。没有开始时不提供“核对状态”着色（这时没有“本次”的状态），格子按“能不能读”着色；核对开始后出现切换，并自动切到“核对状态”。', el: <FileVerifyStory blob={pano} v={vIdle} /> },
    { id: 'fv-running', title: '核对中（大文件）', desc: '40 GiB、640 个 tile，进度 42%：已核对的格子是绿色（无误），斜纹是正在核对的，灰色是等待核对的，红点是已经发现有问题的。可以取消，已得到的结果保留。', el: <FileVerifyStory blob={wedding} v={vRunning} /> },
    { id: 'fv-running-offline', title: '核对中，有存储位置离线', desc: '离线的外置盘上的副本读不到，格子标成“接入不上”（黄色斜纹），不下结论。', el: <FileVerifyStory blob={pano} v={vRunningOffline} firstTile={1} /> },
    { id: 'fv-cancelled', title: '已取消', desc: '已核对的结果保留，本次未核对的格子保持灰色；可以重新核对。', el: <FileVerifyStory blob={wedding} v={vCancelled} /> },
    { id: 'fv-ok', title: '核对完成，全部无误', desc: '', el: <FileVerifyStory blob={pano} v={vOk} /> },
    { id: 'fv-unreachable', title: '核对完成，一部分接入不上', desc: '能核对的都无误，离线的外置盘上的副本没有核对。', el: <FileVerifyStory blob={pano} v={vUnreachable} firstTile={1} /> },
    { id: 'fv-problems', title: '核对完成，发现问题', desc: '核对完自动修复：另有完好副本的，有问题的副本被隔离，格子变成空心框（等待补齐）；第一个 tile 只有能修的问题，是空心框。没有另一份完好副本的 object 只能报告，数据要从备份找回；第二个 tile 里有一个这样的 object，保持红色。', el: <FileVerifyStory blob={pano} v={vProblems} /> },
    { id: 'fv-undecodable', title: '核对完成，有内容解不开', desc: '副本都是完好的，但其中一个 object 解不开：单独说明，不算副本损坏、不隔离，所在的格子标成有问题。', el: <FileVerifyStory blob={pano} v={vUndecodable} firstTile={0} /> },
    { id: 'fv-unopened', title: '核对完成，缺主密钥', desc: '没有好副本，但坏了的那份旁边还有一个打不开的文件，可能是好的：不说丢失，说出要哪把主密钥。', el: <FileVerifyStory blob={pano} v={vUnopened} firstTile={1} /> },
    { id: 'fv-problems-paused', title: '核对完成，有存储位置暂停了自动修复', desc: '和上一个是同样的问题，但丢失的副本所在的存储位置一次丢失了大量副本，暂停了自动修复：丢失的那份不隔离，格子保持红色，标“暂停了自动修复，没有隔离”，并说明到任务页处理；损坏的照常隔离。两份都有问题的 object 里丢失的那份不下结论，算“暂时无法修复”，不报告丢失。', el: <FileVerifyStory blob={pano} v={vProblemsPaused} /> },
  ],
} satisfies StoryGroup
