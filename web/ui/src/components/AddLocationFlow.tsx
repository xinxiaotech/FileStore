import { useEffect, useRef, useState } from 'react'
import { ApiError, errorText, failText } from '../api'
import { getDrivers } from '../api/drivers'
import { addLocation, DIR_DRIVER, getLocations, setDesired, setLocationTags, tagsProblem } from '../api/locations'
import { getEncryption } from '../api/encryption'
import { previewLocation } from '../api/locationPreview'
import { browseDir, lastSegment } from '../api/serverDirs'
import { useApp } from '../app'
import { useLoad } from '../hooks'
import { canEncrypt } from '../model/encryption'
import { canEnable, configProblem, nameSource } from '../model/driver'
import { enableWithoutAsking } from '../model/locationPreview'
import type { Tag } from '../model/tag'
import { AddLocationDialog, NameTagsDialog } from '../views/LocationDialogs'
import { Dialog, Note } from '../views/parts'
import { MasterKeyFlow } from './MasterKeyFlow'
import { EnableLocation } from './EnableLocation'
import { navigate } from '../route'
import { Overlay } from './Overlay'
import { ServerDirPicker } from './ServerDirPicker'

/** 在“名称与标签”那一步填过的东西：回上一步再回来时接着用（配置换了就重新按它起名）。 */
interface Named {
  /** 按什么起的名：目录，或者别的驱动里代表这个存储位置的那一项。 */
  forSource: string
  name: string
  tags: Tag[]
}

/** 驱动的配置：配置项 → 填的值。 */
type Config = Record<string, string>

interface NameStep {
  at: 'name'
  driver: string
  config: Config
  encrypt: boolean
  source: string
  name: string
  tags: Tag[]
}

type Step =
  | { at: 'config'; driver?: string; config?: Config; encrypt?: boolean; named?: Named }
  /** 给配置项 key 选目录。 */
  | { at: 'browse'; driver: string; config: Config; encrypt?: boolean; key: string; named?: Named }
  /** 选了加密、还没有备份过主密钥：先备份，再到名称与标签。 */
  | { at: 'master'; then: NameStep }
  | NameStep
  /** 已经添加好了，是待启用。warning：标签没有设上。 */
  | { at: 'enable'; name: string; warning?: string }

/**
 * 添加存储位置：选驱动、按它声明的配置项填配置（目录可以让服务端列出来选）→ 名称与标签 → 添加（这时是待启用）→ 预览启用会复制什么 → 启用。
 * 没有要复制的数据、也没有要提醒的时不再问，直接启用并说明；文件系统里还没有数据时多半是这样，按钮写“添加并启用”。
 * 添加之后关掉对话框时回调 onAdded（带新存储位置的 ID，取不到时不带），再回调 onClose。
 */
export function AddLocationFlow({ onAdded, onClose }: { onAdded: (id?: string) => void; onClose: () => void }) {
  const { locations, notify, reload } = useApp()
  const drivers = useLoad(getDrivers)
  const encryption = useLoad(getEncryption)
  const needsBackup = encryption.data != null && encryption.data.current == null && !canEncrypt(encryption.data)
  const [step, setStep] = useState<Step>({ at: 'config' })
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

  const toName = async (driver: string, config: Config, encrypt: boolean, named?: Named) => {
    const d = drivers.data?.find((x) => x.name === driver)
    if (!d) {
      setError('没有可用的驱动。')
      return
    }
    const problem = configProblem(d.settings, config)
    if (problem) {
      setError(problem)
      return
    }
    const source = nameSource(d.settings, config)
    // 外部驱动的目录可以还没有（由驱动建），只有本地目录先看一眼。
    if (driver === DIR_DRIVER) {
      setBusy(true)
      setError(undefined)
      try {
        await browseDir(source)
      } catch (e) {
        // 只拦“这个目录打不开”；没有权限让服务端列目录（403）或别的问题不拦，留给添加那一步报告。
        if (e instanceof ApiError && e.status === 400) {
          setBusy(false)
          setError(errorText(e))
          return
        }
      }
      setBusy(false)
    }
    const name = named?.forSource === source ? named.name : lastSegment(source) || d.title
    const next: NameStep = { at: 'name', driver, config, encrypt, source, name, tags: named?.tags ?? [] }
    if (open.current) go(encrypt && needsBackup ? { at: 'master', then: next } : next)
  }

  const add = async (s: NameStep, v: { name: string; tags: Tag[] }) => {
    const name = v.name.trim()
    const problem = !name ? '名称不能为空。' : locations.some((l) => l.name === name) ? `已有名为“${name}”的存储位置，换一个名字。` : tagsProblem(v.tags)
    if (problem) {
      setError(problem)
      return
    }
    setBusy(true)
    setError(undefined)
    try {
      await addLocation(name, s.driver, s.config, s.encrypt)
    } catch (e) {
      setBusy(false)
      setError(errorText(e))
      if (!open.current) notify('bad', failText(`添加“${name}”没有成功`, e))
      return
    }
    // 标签另外设置：添加已经成功，设不上也不算添加失败。还没有启用，所以不会先按没有标签的放数据。
    let warning: string | undefined
    if (v.tags.some((t) => t.key.trim())) {
      try {
        await setLocationTags(name, v.tags)
      } catch (e) {
        warning = `${failText('标签没有设上', e)}。最好先不启用，在它的详情里重新编辑标签。`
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
    const now = (step.config[step.key] ?? '').trim()
    const back = (dir: string) => go({ at: 'config', driver: step.driver, config: { ...step.config, [step.key]: dir }, encrypt: step.encrypt, named: step.named })
    const label = drivers.data?.find((d) => d.name === step.driver)?.settings.find((s) => s.key === step.key)?.label
    return <ServerDirPicker title={step.driver === DIR_DRIVER ? '选择存储位置的目录' : `选择“${label ?? step.key}”`} start={/^(\/|[A-Za-z]:)/.test(now) ? now : ''} onPick={back} onClose={() => back(step.config[step.key] ?? '')} />
  }
  if (step.at === 'master') {
    const { then } = step
    return (
      <MasterKeyFlow
        purpose="start"
        onClose={onClose}
        onDone={(_, shown) => {
          if (!shown) return notify('ok', '主密钥备份好了。')
          void encryption.reload()
          go(then)
        }}
      />
    )
  }
  return (
    <Overlay onClose={onClose} dirty={step.at === 'name' || step.config != null}>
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
          drivers={drivers.data.filter((d) => d.state === 'enabled')}
          notEnabled={drivers.data.filter(canEnable).map((d) => d.title)}
          initialDriver={step.driver}
          initialConfig={step.config}
          initialEncrypt={step.encrypt}
          needsBackup={needsBackup}
          firstData={firstData}
          busy={busy}
          error={error}
          onCancel={onClose}
          onBrowse={(v) => go({ at: 'browse', ...v, named: step.named })}
          onNext={(v) => void toName(v.driver, v.config, v.encrypt, step.named)}
          onOpenDrivers={() => {
            onClose()
            navigate('drivers')
          }}
        />
      ) : (
        <NameTagsDialog
          suggestedName={step.name}
          suggestedTags={step.tags}
          firstData={firstData}
          taken={locations.map((l) => l.name)}
          busy={busy}
          error={error}
          onCancel={onClose}
          onBack={(v) => go({ at: 'config', driver: step.driver, config: step.config, encrypt: step.encrypt, named: { forSource: step.source, ...v } })}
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
