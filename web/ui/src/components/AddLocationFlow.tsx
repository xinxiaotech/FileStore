import { useEffect, useRef, useState } from 'react'
import { ApiError, errorText } from '../api'
import { addLocation, DIR_DRIVER, getDrivers, getLocations, setDesired, setLocationTags, tagsProblem } from '../api/locations'
import { previewLocation } from '../api/locationPreview'
import { browseDir, lastSegment } from '../api/serverDirs'
import { useApp } from '../app'
import { useLoad } from '../hooks'
import { enableWithoutAsking } from '../model/locationPreview'
import type { Tag } from '../model/tag'
import { AddLocationDialog, NameTagsDialog } from '../views/LocationDialogs'
import { Dialog, Note } from '../views/parts'
import { EnableLocation } from './EnableLocation'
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
  /** 已经添加好了，是待启用。warning：标签没有设上。 */
  | { at: 'enable'; name: string; warning?: string }

/**
 * 添加存储位置：选驱动和目录（可以让服务端列目录来选）→ 名称与标签 → 添加（这时是待启用）→ 预览启用会复制什么 → 启用。
 * 没有要复制的数据、也没有要提醒的时不再问，直接启用并说明；文件系统里还没有数据时多半是这样，按钮写“添加并启用”。
 * 添加之后关掉对话框时回调 onAdded（带新存储位置的 ID，取不到时不带），再回调 onClose。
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

  const firstData = locations.every((l) => l.objectCount === 0)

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
    // 标签另外设置：添加已经成功，设不上也不算添加失败。还没有启用，所以不会先按没有标签的放数据。
    let warning: string | undefined
    if (v.tags.some((t) => t.key.trim())) {
      try {
        await setLocationTags(name, v.tags)
      } catch (e) {
        warning = `标签没有设上：${errorText(e)}。最好先不启用，在它的详情里重新编辑标签。`
      }
    }
    // 没有数据要搬时直接启用；有要搬的、要提醒的、没算出来或者一会儿算不完，就到下一步说明。
    if (!warning) {
      const enabled = await enableIfNothingMoves(name).catch(() => false)
      if (enabled) {
        reload()
        notify('ok', firstData ? `已添加并启用“${name}”。` : `已添加“${name}”。没有要复制的数据，已启用。`)
        if (open.current) void finish(name)
        return
      }
    }
    reload()
    setBusy(false)
    if (open.current) go({ at: 'enable', name, warning })
    else notify(warning ? 'bad' : 'ok', `已添加“${name}”，还没有启用。${warning ?? ''}`)
  }

  /** 添加好了，关掉对话框，打开它的详情。 */
  const finish = async (name: string) => {
    const id = await getLocations().then((ls) => ls.find((l) => l.name === name)?.id, () => undefined)
    if (!open.current) return
    onAdded(id)
    onClose()
  }

  if (step.at === 'enable') {
    const later = () => {
      notify('ok', `已添加“${step.name}”，还没有启用。要用它时在它的详情里点“启用”。`)
      void finish(step.name)
    }
    return (
      <Overlay key="enable" onClose={later}>
        <EnableLocation name={step.name} adding auto={!step.warning} warning={step.warning} onCancel={later} onEnabled={() => void finish(step.name)} />
      </Overlay>
    )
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
          firstData={firstData}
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
          firstData={firstData}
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

/** 预览启用，没有数据要搬、现在也写得了就启用；返回启用了没有。副本很多、一会儿算不完时不等：下一步显示进度。 */
async function enableIfNothingMoves(name: string): Promise<boolean> {
  const abort = new AbortController()
  const timer = setTimeout(() => abort.abort(), 1500)
  const p = await previewLocation({ name, change: 'enable' }, undefined, abort.signal).finally(() => clearTimeout(timer))
  if (!enableWithoutAsking(p)) return false
  await setDesired(name, 'enabled')
  return true
}
