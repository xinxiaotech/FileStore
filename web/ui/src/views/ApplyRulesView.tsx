import { useEffect, useRef } from 'react'
import { dateTime, size } from '../format'
import { APPLY_GROUPS, changeText, shownWhenEmpty, type ApplyDir, type ApplyGroupId, type ApplyRulesData } from '../model/applyRules'
import { Card, Chip, Kv, Note, PageHead } from './parts'

export interface ApplyRulesViewProps {
  data: ApplyRulesData
  /** 展开的子目录，写成“组:子目录”。 */
  expanded: string[]
  onGroup: (group: ApplyGroupId, on: boolean) => void
  onDir: (group: ApplyGroupId, path: string, on: boolean) => void
  onFile: (group: ApplyGroupId, path: string, name: string, on: boolean) => void
  onExpand: (group: ApplyGroupId, path: string) => void
  onBack: () => void
  onStart: () => void
}

/** 全选、全不选或部分选中的勾选框。 */
function TriCheck({ on, of, label, onChange }: { on: number; of: number; label: string; onChange: (on: boolean) => void }) {
  const ref = useRef<HTMLInputElement>(null)
  useEffect(() => {
    if (ref.current) ref.current.indeterminate = on > 0 && on < of
  }, [on, of])
  return <input ref={ref} type="checkbox" aria-label={label} checked={of > 0 && on === of} disabled={of === 0} onChange={(e) => onChange(e.target.checked)} />
}

const changesText = (d: { changes: ApplyDir['changes'] }) => d.changes.map(changeText).join('；')
const dirName = (p: string) => p || '（这个目录本身）'

export function ApplyRulesView({ data: d, expanded, onGroup, onDir, onFile, onExpand, onBack, onStart }: ApplyRulesViewProps) {
  const count = (id: ApplyGroupId) => {
    const dirs = d.groups.find((g) => g.id === id)?.dirs ?? []
    return { on: dirs.reduce((a, x) => a + x.onCount, 0), of: dirs.reduce((a, x) => a + x.fileCount, 0) }
  }
  const anyOn = APPLY_GROUPS.some((g) => count(g.id).on > 0)
  const nothing = APPLY_GROUPS.every((g) => count(g.id).of === 0)
  const groups = APPLY_GROUPS.filter((g) => shownWhenEmpty(g.id) || count(g.id).of > 0)
  return (
    <div className="fs">
      <p style={{ margin: '0 0 8px' }}><a href="#back" onClick={(e) => { e.preventDefault(); onBack() }}>← 返回放置策略</a></p>
      <PageHead
        title={`对已有文件应用：${d.dir}`}
        lead={`按 ${d.dir} 及上级目录的新文件规则，重算这里已有的 ${d.fileTotal.toLocaleString()} 个普通文件的标签。先看会改什么，取消不想要的，再开始。`}
      />
      <div className="stack">
        {d.uploading.length > 0 && (
          <Note kind="info">
            {`另有 ${d.uploading.length.toLocaleString()} 个文件正在上传，没有算：${d.uploading.slice(0, 5).join('、')}${d.uploading.length > 5 ? ' 等' : ''}。它们建的时候已经按上传完的名字打了规则标签。`}
          </Note>
        )}
        {nothing ? (
          <Card>
            <p style={{ margin: 0 }}>没有要改的：这里的文件带着的标签和现在的规则给的一致。</p>
          </Card>
        ) : (
          <>
            <Card title="选中的改动">
              <div className="stack" style={{ gap: 12 }}>
                <Kv
                  label={170}
                  rows={[
                    ...groups.map((g): [string, string] => {
                      const c = count(g.id)
                      return [g.title, c.of === 0 ? '没有' : `${c.on.toLocaleString()} / ${c.of.toLocaleString()} 个文件`]
                    }),
                    [
                      '对放置的影响',
                      d.impact === null ? (
                        <span className="muted" key="i">按当前选择重新计算中…</span>
                      ) : d.impact.files === 0 ? (
                        '没有文件换策略'
                      ) : (
                        <span key="i">{`${d.impact.files.toLocaleString()} 个文件换策略，要复制 ${size(d.impact.copyBytes)}`}<br /><span className="muted">{d.impact.moves.join('；')}</span></span>
                      ),
                    ],
                  ]}
                />
                {d.impact?.notes?.map((n) => <Note kind="warn" key={n}>{n}</Note>)}
                <Note kind="info">
                  {`改动按 ${dateTime(d.computedAt)} 的规则和标签算出。开始后作为后台任务执行，会对选中的文件重新算一遍，结果和这里列出的不同的文件跳过，在结果里列出。取消的选择只对这一次有效。`}
                </Note>
              </div>
            </Card>
            {groups.map((g) => {
              const group = d.groups.find((x) => x.id === g.id)
              const c = count(g.id)
              return (
                <Card
                  key={g.id}
                  title={
                    <label className="row" style={{ gap: 8 }}>
                      <TriCheck on={c.on} of={c.of} label={`选中全部：${g.title}`} onChange={(v) => onGroup(g.id, v)} />
                      {g.title}
                    </label>
                  }
                  right={<Chip kind={c.of === 0 ? 'mute' : c.on === 0 ? 'mute' : 'info'}>{c.of === 0 ? '没有' : `选中 ${c.on.toLocaleString()} / ${c.of.toLocaleString()}`}</Chip>}
                >
                  <p className="muted" style={{ margin: '0 0 8px' }}>{g.desc}{g.defaultOn ? '' : '默认不选。'}</p>
                  {group && group.dirs.length > 0 && (
                    <div className="table-wrap">
                      <table style={{ minWidth: 560, tableLayout: 'fixed' }}>
                        <colgroup><col style={{ width: 40 }} /><col style={{ width: '30%' }} /><col style={{ width: 110 }} /><col /><col style={{ width: 80 }} /></colgroup>
                        <thead><tr><th /><th>子目录</th><th>文件</th><th>改动</th><th /></tr></thead>
                        <tbody>
                          {group.dirs.map((x) => {
                            const key = `${g.id}:${x.path}`
                            const open = expanded.includes(key)
                            return [
                              <tr key={key}>
                                <td><TriCheck on={x.onCount} of={x.fileCount} label={`选中 ${dirName(x.path)} 的全部文件`} onChange={(v) => onDir(g.id, x.path, v)} /></td>
                                <td className="mono" style={{ wordBreak: 'break-all' }}>{dirName(x.path)}</td>
                                <td>{x.onCount === x.fileCount ? x.fileCount.toLocaleString() : `${x.onCount.toLocaleString()} / ${x.fileCount.toLocaleString()}`}</td>
                                <td>{changesText(x)}</td>
                                <td><button type="button" className="btn small" aria-expanded={open} onClick={() => onExpand(g.id, x.path)}>{open ? '收起' : '展开'}</button></td>
                              </tr>,
                              ...(open
                                ? [
                                    ...(x.files ?? []).map((f) => (
                                      <tr key={`${key}/${f.name}`} className="sub-row">
                                        <td />
                                        <td style={{ wordBreak: 'break-all' }}>
                                          <label className="row" style={{ gap: 8, flexWrap: 'nowrap' }}>
                                            <input type="checkbox" checked={f.on} onChange={(e) => onFile(g.id, x.path, f.name, e.target.checked)} />
                                            {f.name}
                                          </label>
                                        </td>
                                        <td />
                                        <td className="muted">{changesText(f)}</td>
                                        <td />
                                      </tr>
                                    )),
                                    ...((x.files?.length ?? 0) < x.fileCount
                                      ? [
                                          <tr key={`${key}/more`} className="sub-row">
                                            <td />
                                            <td colSpan={4} className="muted">{`还有 ${(x.fileCount - (x.files?.length ?? 0)).toLocaleString()} 个文件没有列出；按子目录勾选或取消时包括它们。`}</td>
                                          </tr>,
                                        ]
                                      : []),
                                  ]
                                : []),
                            ]
                          })}
                        </tbody>
                      </table>
                    </div>
                  )}
                </Card>
              )
            })}
          </>
        )}
        <div className="row" style={{ justifyContent: 'flex-end' }}>
          <button type="button" className="btn" onClick={onBack}>{nothing ? '返回' : '取消'}</button>
          {!nothing && <button type="button" className="btn primary" disabled={!anyOn || d.impact === null} onClick={onStart}>开始应用</button>}
        </div>
      </div>
    </div>
  )
}
