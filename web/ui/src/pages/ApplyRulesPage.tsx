import { useCallback, useEffect, useRef, useState } from 'react'
import { ApiError, errorText, failText } from '../api'
import { fileKey, planApply, startApply, viewApply, type ApplyPlanView, type ApplySelection } from '../api/rules'
import { startedHere } from '../api/tasks'
import { useApp } from '../app'
import type { ApplyDir, ApplyGroupId } from '../model/applyRules'
import { navigate } from '../route'
import { ApplyRulesView } from '../views/ApplyRulesView'
import { LoadFailed, Loading } from '../views/parts'

const emptySelection = (): ApplySelection => ({ groups: new Map(), dirs: new Map(), files: new Map() })

/**
 * “对已有文件应用”的确认页：先让后端列出改动（记在常驻进程里，有编号），挑选变了就按新的挑选
 * 重新要各组的数字和对放置的影响；开始后作为后台任务执行，转到任务页看进度和结果。
 */
export function ApplyRulesPage({ dir }: { dir: string }) {
  const app = useApp()
  const [plan, setPlan] = useState<ApplyPlanView>()
  const [error, setError] = useState<string>()
  const [sel, setSel] = useState<ApplySelection>(emptySelection)
  const [expanded, setExpanded] = useState<string[]>([])
  const [starting, setStarting] = useState(false)
  /** 第几次要视图：晚到的旧结果不要盖掉新的。 */
  const turn = useRef(0)

  const fetchPlan = useCallback(() => {
    const t = ++turn.current
    planApply(dir).then(
      (v) => t === turn.current && setPlan(v),
      (e: unknown) => t === turn.current && setError(errorText(e)),
    )
  }, [dir])
  useEffect(fetchPlan, [fetchPlan])
  /** 重新列出：挑选从默认开始。 */
  const list = () => {
    setPlan(undefined)
    setError(undefined)
    setSel(emptySelection())
    fetchPlan()
  }

  if (!plan) {
    return <div className="fs">{error ? <LoadFailed what={`${dir} 要改的标签`} error={error} onRetry={list} /> : <Loading what={`${dir} 要改的标签`} />}</div>
  }

  /** 挑选变了：先在页面上改好勾选，放置影响等后端重新算。 */
  const change = (next: ApplySelection, local: (g: ApplyGroupId, d: ApplyDir) => ApplyDir) => {
    setSel(next)
    const groups = plan.data.groups.map((g) => ({ ...g, dirs: g.dirs.map((d) => local(g.id, d)) }))
    setPlan({ ...plan, data: { ...plan.data, groups, impact: null } })
    const t = ++turn.current
    viewApply(plan.plan, next).then(
      (v) => t === turn.current && setPlan(v),
      (e: unknown) => {
        if (t !== turn.current) return
        // 列出的改动已经不在了（常驻进程重启过，或别处又列出了好几次）：重新列出。
        if (e instanceof ApiError && e.status === 409) {
          app.notify('bad', `${errorText(e)}。已重新列出。`)
          return list()
        }
        app.notify('bad', `按新的挑选重算失败：${errorText(e)}`)
      },
    )
  }
  const all = (d: ApplyDir, on: boolean): ApplyDir => ({ ...d, onCount: on ? d.fileCount : 0, files: d.files?.map((f) => ({ ...f, on })) })
  /** 这个组、这个子目录里逐个列出的文件的挑选键。 */
  const fileKeysIn = (g: ApplyGroupId, d: ApplyDir) => (d.files ?? []).map((f) => `${g}:${plan.inodes.get(fileKey(g, d.path, f.name))}`)

  const onGroup = (g: ApplyGroupId, on: boolean) => {
    const next = { groups: new Map(sel.groups).set(g, on), dirs: new Map(sel.dirs), files: new Map(sel.files) }
    // 整组勾上或取消：之前对这一组的子目录和文件的挑选不再算。
    for (const k of [...next.dirs.keys()]) if (k.startsWith(`${g}:`)) next.dirs.delete(k)
    for (const k of [...next.files.keys()]) if (k.startsWith(`${g}:`)) next.files.delete(k)
    change(next, (id, d) => (id === g ? all(d, on) : d))
  }
  const onDir = (g: ApplyGroupId, path: string, on: boolean) => {
    const next = { groups: new Map(sel.groups), dirs: new Map(sel.dirs).set(`${g}:${path}`, on), files: new Map(sel.files) }
    const d = plan.data.groups.find((x) => x.id === g)?.dirs.find((x) => x.path === path)
    if (d) for (const k of fileKeysIn(g, d)) next.files.delete(k)
    change(next, (id, x) => (id === g && x.path === path ? all(x, on) : x))
  }
  const onFile = (g: ApplyGroupId, path: string, name: string, on: boolean) => {
    const ino = plan.inodes.get(fileKey(g, path, name))
    if (ino === undefined) return
    const next = { groups: new Map(sel.groups), dirs: new Map(sel.dirs), files: new Map(sel.files).set(`${g}:${ino}`, on) }
    change(next, (id, x) =>
      id === g && x.path === path ? { ...x, onCount: x.onCount + (on ? 1 : -1), files: x.files?.map((f) => (f.name === name ? { ...f, on } : f)) } : x,
    )
  }
  const start = () => {
    if (starting) return
    setStarting(true)
    startApply(plan.plan, sel)
      .then(
        (s) => {
          startedHere.add(s.id)
          app.notify('ok', s.queued ? `对 ${dir} 应用新文件规则排在同种任务后面，等它结束后开始；进度和结果在任务页。` : `已开始对 ${dir} 应用新文件规则，进度和结果在任务页。`)
          navigate('tasks')
        },
        (e: unknown) => {
          if (e instanceof ApiError && e.status === 409) {
            app.notify('bad', `${errorText(e)}。已重新列出，请再确认一次。`)
            return list()
          }
          app.notify('bad', failText('没能开始', e))
        },
      )
      .finally(() => setStarting(false))
  }

  return (
    <ApplyRulesView
      data={plan.data}
      expanded={expanded}
      onGroup={onGroup}
      onDir={onDir}
      onFile={onFile}
      onExpand={(g, path) => {
        const k = `${g}:${path}`
        setExpanded(expanded.includes(k) ? expanded.filter((x) => x !== k) : [...expanded, k])
      }}
      onBack={() => navigate('policy')}
      onStart={start}
    />
  )
}
