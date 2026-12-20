import { size } from '../format'
import type { VerifyRun } from '../model/verify'
import { Card, Chip, Note } from './parts'
import { UnreachableTip } from './VerifyTips'

export type VerifyAction = 'start' | 'cancel' | 'repair'

export interface VerifyPanelProps {
  run: VerifyRun
  onAction: (a: VerifyAction) => void
  /** 点问题列表里的一条，在存储结构里定位到它所在的 tile。 */
  onSelectTile: (index: number) => void
}

const SHOWN = 5
const hex = (id: string) => id.slice(0, 6)

/** 核对单个文件：开始前说明开销，进行中有进度和取消，结束后只报告；修复要用户另外确认。 */
export function VerifyPanel({ run, onAction, onSelectTile }: VerifyPanelProps) {
  const { phase, plan, done, counts, problems, unreachableAt, removed } = run
  const fixable = problems.filter((p) => p.repairable)
  const lost = new Set(problems.filter((p) => !p.repairable && !p.waiting).map((p) => p.objectId))
  const waiting = new Set(problems.filter((p) => p.waiting).map((p) => p.objectId))
  const bad = counts.corrupt + counts.missing
  const percent = plan.replicaCount === 0 ? 0 : Math.round((done / plan.replicaCount) * 100)
  return (
    <Card title="完整性检查" right={phase === 'running' ? <Chip kind="info">核对中</Chip> : undefined}>
      <div className="stack" style={{ gap: 12 }}>
        {phase === 'idle' && (
          <>
            <div className="muted">逐个读出这个文件的所有副本，核对大小和校验和。只报告结果，不会改动任何数据。</div>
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
            {phase === 'done' && bad === 0 && counts.unreachable === 0 && <div className="muted">所有副本的大小和校验和都对得上。</div>}
            {counts.unreachable > 0 && (
              <Note kind="warn">{counts.unreachable} 份副本所在的 <b>{unreachableAt.join('、')}</b> 暂时读不到（离线、需要登录或出错），没有核对，也不能说它们有没有问题。恢复之后再核对。</Note>
            )}
          </>
        )}

        {phase === 'repaired' && removed > 0 && (
          <Note kind="warn">已移除 {removed} 份有问题的副本记录，等待后台从完好的副本补齐。补齐之前，这些数据的副本数低于预期位置的要求；格子里空心框的就是还在等待补齐的。</Note>
        )}

        {problems.length > 0 && (
          <div>
            <div className="label">{phase === 'repaired' ? '仍然有问题的副本' : '有问题的副本'}（{problems.length}）</div>
            {problems.slice(0, SHOWN).map((p) => (
              <div className="vprob" key={`${p.objectId}-${p.location}`}>
                <Chip kind="bad">{p.state === 'missing' ? '丢失' : '损坏'}</Chip>
                <span>
                  <a href="#tile" onClick={(e) => { e.preventDefault(); onSelectTile(p.tile) }}>tile {p.tile}</a>
                  {' · object '}<span className="mono">{hex(p.objectId)}</span>
                  <span className="muted" style={{ display: 'block' }}>{p.location}</span>
                </span>
                <span className="muted">{phase === 'running' ? '' : p.repairable ? '可修复' : p.waiting ? '暂时无法修复' : 'object 已丢失'}</span>
              </div>
            ))}
            {problems.length > SHOWN && <div className="muted" style={{ marginTop: 6 }}>还有 {problems.length - SHOWN} 条。</div>}
          </div>
        )}

        {lost.size > 0 && (
          <Note kind="bad">
            <b>{lost.size} 个 object 丢失</b>：没有任何一份完好的副本，也没有接入不上的副本，这部分数据已无法找回，读到它（上面列出的 tile）会失败。请从备份找回这个文件，重新上传覆盖它。系统不会自动删除或改动这部分的记录。
          </Note>
        )}
        {waiting.size > 0 && (
          <Note kind="warn">
            <b>{waiting.size} 个 object 暂时无法修复</b>：读到的副本有问题，另一份所在的存储位置接入不上。等它恢复后再核对；在那之前系统不会删除或改动这些副本的记录。
          </Note>
        )}

        {phase === 'done' && fixable.length > 0 && (
          <div className="stack" style={{ gap: 8 }}>
            <div className="muted">
              修复会移除有问题的副本记录（物理文件先交给待删除，保留一段宽限期），再由后台从完好的副本补齐。修复前会对这些副本重新核对一次，已经好了的不会被移除。
            </div>
            <div><button type="button" className="btn primary" onClick={() => onAction('repair')}>尝试修复 {fixable.length} 份</button></div>
          </div>
        )}

        {(phase === 'cancelled' || phase === 'done' || phase === 'repaired') && (
          <div><button type="button" className="btn" onClick={() => onAction('start')}>重新核对</button></div>
        )}
      </div>
    </Card>
  )
}
