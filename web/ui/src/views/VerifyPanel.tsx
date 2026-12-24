import { size } from '../format'
import type { VerifyRun } from '../model/verify'
import { Card, Chip, Note } from './parts'
import { UnreachableTip } from './VerifyTips'

/** close：关掉结果，回到没有核对过的样子。 */
export type VerifyAction = 'start' | 'cancel' | 'close'

export interface VerifyPanelProps {
  run: VerifyRun
  onAction: (a: VerifyAction) => void
  /** 点问题列表里的一条，在存储结构里定位到它所在的 tile。 */
  onSelectTile: (index: number) => void
}

const SHOWN = 5
const hex = (id: string) => id.slice(0, 6)

/**
 * 核对单个文件：开始前说明开销，进行中有进度和取消；核对完自动修复能修的（隔离有问题的副本），其余只报告。
 * 所在的存储位置暂停了自动修复的有问题的副本不隔离，说明原因。
 */
export function VerifyPanel({ run, onAction, onSelectTile }: VerifyPanelProps) {
  const { phase, plan, done, counts, problems, undecodable, unreachableAt, quarantined } = run
  const unrepaired = problems.filter((p) => p.unrepaired).length
  const held = problems.filter((p) => p.unrepaired && p.held).length
  // 还没核对完的不下“丢失”的结论：这个 object 剩下的副本可能是好的。
  const lost = phase === 'done' ? new Set(problems.filter((p) => !p.quarantined && !p.unrepaired && !p.waiting).map((p) => p.objectId)) : new Set<string>()
  const waiting = new Set(problems.filter((p) => p.waiting && !p.unopened).map((p) => p.objectId))
  const unopened = new Map(problems.flatMap((p) => (p.unopened ? [[p.objectId, p.unopened]] : [])))
  const bad = counts.corrupt + counts.missing
  const percent = plan.replicaCount === 0 ? 0 : Math.round((done / plan.replicaCount) * 100)
  return (
    <Card title="完整性检查" right={phase === 'running' ? <Chip kind="info">核对中</Chip> : undefined}>
      <div className="stack" style={{ gap: 12 }}>
        {phase === 'idle' && (
          <>
            <div className="muted">逐个读出这个文件的所有副本，核对大小和校验和。核对完，损坏或丢失的副本只要它的 object 另有一份好副本，就自动修复：有问题的副本被隔离（不再算数，文件留着），再由调和器补一份；没有好副本的只报告。</div>
            <div>要读出 {plan.replicaCount} 份副本，共 {size(plan.bytes)}。</div>
            {plan.remote.length > 0 && <Note kind="warn">其中 <b>{plan.remote.join('、')}</b> 在网络上，读出会产生流量，也会比较慢。</Note>}
            <div><button type="button" className="btn primary" onClick={() => onAction('start')}>核对这个文件</button></div>
          </>
        )}

        {phase === 'running' && (
          <>
            <div className="progress" role="progressbar" aria-label="核对进度" aria-valuemin={0} aria-valuemax={plan.replicaCount} aria-valuenow={done}>
              <div className="bar"><b style={{ width: `${percent}%` }} /></div>
            </div>
            <div>已核对 {done} / {plan.replicaCount} 份副本 · {percent}%</div>
            <div className="muted">右边的格子会随进度着色。取消之后，已经得到的结果保留。</div>
            <div><button type="button" className="btn" onClick={() => onAction('cancel')}>取消</button></div>
          </>
        )}

        {phase === 'cancelled' && (
          <Note kind="info">已取消：核对了 {done} / {plan.replicaCount} 份副本，已得到的结果保留，本次未核对的格子保持灰色。</Note>
        )}

        {phase !== 'idle' && (
          <>
            <div className="row" style={{ gap: 8 }}>
              <Chip kind="ok">无误 {counts.ok}</Chip>
              <Chip kind={counts.corrupt > 0 ? 'bad' : 'mute'}>损坏 {counts.corrupt}</Chip>
              <Chip kind={counts.missing > 0 ? 'bad' : 'mute'}>丢失 {counts.missing}</Chip>
              <Chip kind={counts.unreachable > 0 ? 'warn' : 'mute'}>接入不上 {counts.unreachable}</Chip>
              {counts.unreachable > 0 && <UnreachableTip />}
              <span className="muted">按副本计</span>
            </div>
            {phase === 'done' && bad === 0 && counts.unreachable === 0 && undecodable.length === 0 && <div className="muted">所有副本的大小和校验和都对得上。</div>}
            {counts.unreachable > 0 && (
              <Note kind="warn">{counts.unreachable} 份副本所在的 <b>{unreachableAt.join('、')}</b> 暂时读不到（离线、需要登录或出错），没有核对，也不能说它们有没有问题。恢复之后再核对。</Note>
            )}
          </>
        )}

        {phase === 'done' && quarantined > 0 && (
          <Note kind="warn">已自动修复 {quarantined} 份有问题的副本：它们被隔离，等待调和器从好副本补齐。补齐之前，这些数据的副本数低于预期位置的要求；格子里空心框的就是还在等待补齐的。被隔离的副本列在任务页，确认后删除。</Note>
        )}

        {problems.length > 0 && (
          <div>
            <div className="label">有问题的副本（{problems.length}）</div>
            {problems.slice(0, SHOWN).map((p) => (
              <div className="vprob" key={`${p.objectId}-${p.location}`}>
                <Chip kind="bad">{p.state === 'missing' ? '丢失' : '损坏'}</Chip>
                <span>
                  <a href="#tile" onClick={(e) => { e.preventDefault(); onSelectTile(p.tile) }}>tile {p.tile}</a>
                  {' · object '}<span className="mono">{hex(p.objectId)}</span>
                  <span className="muted" style={{ display: 'block' }}>{p.location}</span>
                </span>
                <span className="muted">{phase !== 'done' ? '' : p.quarantined ? '已隔离，等待补齐' : p.unrepaired ? (p.held ? '暂停了自动修复，没有隔离' : '另有好副本，没有隔离') : p.unopened ? '现在读不出来' : p.waiting ? '暂时无法修复' : 'object 已丢失'}</span>
              </div>
            ))}
            {problems.length > SHOWN && <div className="muted" style={{ marginTop: 6 }}>还有 {problems.length - SHOWN} 条。</div>}
          </div>
        )}

        {phase === 'done' && unrepaired > 0 && (
          <Note kind="warn">
            <b>{unrepaired} 份有问题的副本没有修复</b>：它们的 object 另有通过核对的副本，数据还在，读取会自动用好的那份。
            {held > 0 && `其中 ${held} 份所在的存储位置一次丢失了大量副本，暂停了自动修复（多半是路径或挂载出了问题），到任务页处理。`}
            {held < unrepaired && `${held > 0 ? '其余的' : '它们'}在修复前重新核对时情况变了（又读得通，或者好的那份一时读不到），再核对一次。`}
          </Note>
        )}
        {undecodable.length > 0 && (
          <Note kind="bad">
            <b>{undecodable.length} 个 object 解不开</b>：它们的副本是完好的，每份都一样，不是存储位置的问题，没有隔离；读到它会失败。先在设置页检查元数据库；是更新的版本写的就换用那个版本，不然请从备份找回这个文件。
            {undecodable.slice(0, SHOWN).map((u) => (
              <span key={u.objectId} style={{ display: 'block' }}>
                <a href="#tile" onClick={(e) => { e.preventDefault(); onSelectTile(u.tile) }}>tile {u.tile}</a>{' · object '}<span className="mono">{hex(u.objectId)}</span>：{u.why}
              </span>
            ))}
          </Note>
        )}
        {lost.size > 0 && (
          <Note kind="bad">
            <b>{lost.size} 个 object 丢失</b>：没有任何一份完好的副本，也没有接入不上的副本，这部分数据已无法找回，读到它（上面列出的 tile）会失败。请从备份找回这个文件，重新上传覆盖它。系统不会自动删除或改动这部分的记录。
          </Note>
        )}
        {unopened.size > 0 && (
          <Note kind="warn">
            <b>{unopened.size} 个 object 现在读不出来</b>：没有好副本，但坏了的那份旁边还有它的一个文件，说不准好不好，所以不算丢失：
            {[...new Set(unopened.values())].map((why) => <span key={why} style={{ display: 'block' }}>{why}</span>)}
          </Note>
        )}
        {waiting.size > 0 && (
          <Note kind="warn">
            <b>{waiting.size} 个 object 暂时无法修复</b>：读到的副本有问题，另一份所在的存储位置接入不上，或者暂停了自动修复（那份丢失多半只是路径或挂载不对）。等它恢复后再核对；在那之前系统不会删除或改动这些副本的记录。
          </Note>
        )}

        {(phase === 'cancelled' || phase === 'done') && (
          <div className="row" style={{ gap: 8 }}>
            <button type="button" className="btn" onClick={() => onAction('start')}>重新核对</button>
            <button type="button" className="btn" onClick={() => onAction('close')}>关闭结果</button>
          </div>
        )}
      </div>
    </Card>
  )
}
