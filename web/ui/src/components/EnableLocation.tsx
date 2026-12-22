import { useEffect, useRef, useState } from 'react'
import { errorText } from '../api'
import { setDesired } from '../api/locations'
import { useApp } from '../app'
import { enableWithoutAsking } from '../model/locationPreview'
import { EnablePreviewDialog } from '../views/LocationDialogs'
import { useLocationPreview } from './useLocationPreview'

/**
 * 启用一个待启用的存储位置：先预览，确认后启用并报告。adding、warning 见 EnablePreviewDialog。放在 Overlay 里用。
 * auto：刚添加的，算出来没有要复制的、也没有要提醒的就不再问，直接启用。
 */
export function EnableLocation({ name, adding, auto, warning, onCancel, onEnabled }: { name: string; adding?: boolean; auto?: boolean; warning?: string; onCancel: () => void; onEnabled: () => void }) {
  const { notify, reload } = useApp()
  const { state, again, stop } = useLocationPreview({ name, change: 'enable' })
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const plan = state?.at === 'ready' ? state.preview : null
  const unasked = auto === true && state?.at === 'ready' && !state.stale && enableWithoutAsking(state.preview)
  const enable = async () => {
    setBusy(true)
    setError(undefined)
    try {
      await setDesired(name, 'enabled')
    } catch (e) {
      setBusy(false)
      setError(errorText(e))
      return
    } finally {
      reload()
    }
    notify('ok', unasked ? `已添加“${name}”。没有要复制的数据，已启用。` : plan?.cannotWrite ? `“${name}”已启用，但现在还放不了新副本（${plan.cannotWrite}）。` : `“${name}”已启用，开始接收新数据${plan && plan.copy.count > 0 ? '，正在向它复制已有的数据' : ''}。`)
    onEnabled()
  }
  // 只自动启用一次：没启用成的，说明原因，由用户再点。
  const tried = useRef(false)
  const enableRef = useRef(enable)
  useEffect(() => {
    enableRef.current = enable
  })
  useEffect(() => {
    if (!unasked || tried.current) return
    tried.current = true
    void enableRef.current()
  }, [unasked])
  if (state == null) return null
  return <EnablePreviewDialog name={name} adding={adding} auto={auto} warning={warning} preview={state} busy={busy} error={error} onAgain={again} onStop={stop} onCancel={onCancel} onConfirm={() => void enable()} />
}
