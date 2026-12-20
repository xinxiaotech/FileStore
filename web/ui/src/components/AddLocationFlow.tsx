import { useEffect, useRef, useState } from 'react'
import { ApiError, errorText } from '../api'
import { addLocation, DIR_DRIVER, getDrivers, getLocations, setLocationTags, tagsProblem } from '../api/locations'
import { browseDir, lastSegment } from '../api/serverDirs'
import { useApp } from '../app'
import { useLoad } from '../hooks'
import type { Tag } from '../model/tag'
import { AddLocationDialog, NameTagsDialog } from '../views/LocationDialogs'
import { Dialog, Note } from '../views/parts'
import { notImplemented } from './notImplemented'
import { Overlay } from './Overlay'
import { ServerDirPicker } from './ServerDirPicker'

/** 在“名称与标签”那一步填过的东西：回上一步再回来时接着用（目录换了就重新按目录起名）。 */
interface Named {
  forDir: string
  name: string
  tags: Tag[]
}

type Step =
  | { at: 'config'; driver?: string; dir: string; named?: Named }
  | { at: 'browse'; driver: string; dir: string; named?: Named }
  | { at: 'name'; driver: string; dir: string; name: string; tags: Tag[] }

/**
 * 添加存储位置：选驱动和目录（可以让服务端列目录来选）→ 名称与标签 → 添加。
 * 后端还没有“待启用”和启用前预览：添加成功后立即接入并启用，对话框里照实说明。标签在添加之后另外设置。
 * 添加成功后回调 onAdded（带新存储位置的 ID，取不到时不带），再回调 onClose。
 */
export function AddLocationFlow({ onAdded, onClose }: { onAdded: (id?: string) => void; onClose: () => void }) {
  const { locations, notify, reload } = useApp()
  const drivers = useLoad(getDrivers)
  const [step, setStep] = useState<Step>({ at: 'config', dir: '' })
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  // 请求回来时对话框可能已经关了：这时只报告结果，不再动界面。
  const open = useRef(true)
  useEffect(() => {
    open.current = true
    return () => {
      open.current = false
    }
  }, [])

  const go = (s: Step) => {
    setError(undefined)
    setStep(s)
  }

  const toName = async (driver: string, typed: string, named?: Named) => {
    const dir = typed.trim()
    if (!driver) {
      setError('没有可用的驱动。')
      return
    }
    if (driver !== DIR_DRIVER) {
      notImplemented(`用驱动 ${driver} 添加存储位置`, {
        reason: '驱动还不能声明自己的配置项，界面只会填“目录”这一种配置。',
        alternative: '在运行服务的机器上用命令行 filestore location add <名称> --driver <驱动> -c <键>=<值>。',
      })
      return
    }
    if (!dir) {
      setError('先填目录，或者点“浏览…”选一个。')
      return
    }
    setBusy(true)
    setError(undefined)
    try {
      await browseDir(dir)
    } catch (e) {
      // 只拦“这个目录打不开”；没有权限让服务端列目录（403）或别的问题不拦，留给添加那一步报告。
      if (e instanceof ApiError && e.status === 400) {
        setBusy(false)
        setError(errorText(e))
        return
      }
    }
    setBusy(false)
    if (open.current) go({ at: 'name', driver, dir, name: named?.forDir === dir ? named.name : lastSegment(dir), tags: named?.tags ?? [] })
  }

  const add = async (s: Extract<Step, { at: 'name' }>, v: { name: string; tags: Tag[] }) => {
    const name = v.name.trim()
    const problem = !name ? '名称不能为空。' : locations.some((l) => l.name === name) ? `已有名为“${name}”的存储位置，换一个名字。` : tagsProblem(v.tags)
    if (problem) {
      setError(problem)
      return
    }
    setBusy(true)
    setError(undefined)
    try {
      await addLocation(name, s.driver, { path: s.dir })
    } catch (e) {
      setBusy(false)
      setError(errorText(e))
      if (!open.current) notify('bad', `添加“${name}”没有成功：${errorText(e)}`)
      return
    }
    // 标签另外设置：添加已经成功，设不上也不算添加失败。
    let tagError: string | undefined
    if (v.tags.some((t) => t.key.trim())) {
      try {
        await setLocationTags(name, v.tags)
      } catch (e) {
        tagError = errorText(e)
      }
    }
    reload()
    if (tagError) notify('bad', `已添加并启用“${name}”，但标签没有设上：${tagError}。可以在它的详情里再编辑标签。`)
    else notify('ok', `已添加并启用“${name}”。`)
    if (!open.current) return
    const id = await getLocations().then((ls) => ls.find((l) => l.name === name)?.id, () => undefined)
    if (!open.current) return
    onAdded(id)
    onClose()
  }

  if (step.at === 'browse') {
    const back = (dir: string) => go({ at: 'config', driver: step.driver, dir, named: step.named })
    return <ServerDirPicker title="选择存储位置的目录" start={/^(\/|[A-Za-z]:)/.test(step.dir.trim()) ? step.dir.trim() : ''} onPick={back} onClose={() => back(step.dir)} />
  }
  return (
    <Overlay onClose={onClose}>
      {!drivers.data ? (
        <Dialog title="添加存储位置" foot={<button type="button" className="btn" onClick={onClose}>取消</button>}>
          {drivers.error ? (
            <Note kind="bad">
              <b>读取可用的驱动失败：</b>{drivers.error}
              <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={drivers.reload}>重试</button></div>
            </Note>
          ) : (
            <span className="muted" role="status">正在读取可用的驱动…</span>
          )}
        </Dialog>
      ) : step.at === 'config' ? (
        <AddLocationDialog
          drivers={drivers.data.map((d) => ({ value: d.name, label: `${d.name}（${d.description}）` }))}
          initialDriver={step.driver}
          initialDir={step.dir}
          enablesNow
          busy={busy}
          error={error}
          onCancel={onClose}
          onBrowse={(v) => go({ at: 'browse', driver: v.driver, dir: v.dir, named: step.named })}
          onNext={(v) => void toName(v.driver, v.dir, step.named)}
        />
      ) : (
        <NameTagsDialog
          suggestedName={step.name}
          suggestedTags={step.tags}
          enablesNow
          busy={busy}
          error={error}
          onCancel={onClose}
          onBack={(v) => go({ at: 'config', driver: step.driver, dir: step.dir, named: { forDir: step.dir, ...v } })}
          onNext={(v) => void add(step, v)}
        />
      )}
    </Overlay>
  )
}
