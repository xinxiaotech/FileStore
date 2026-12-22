import { useState } from 'react'
import { errorText } from '../api'
import { setDesired } from '../api/locations'
import { useApp } from '../app'
import { EnablePreviewDialog } from '../views/LocationDialogs'
import { useLocationPreview } from './useLocationPreview'

/** 启用一个待启用的存储位置：先预览，确认后启用并报告。adding、warning 见 EnablePreviewDialog。放在 Overlay 里用。 */
export function EnableLocation({ name, adding, warning, onCancel, onEnabled }: { name: string; adding?: boolean; warning?: string; onCancel: () => void; onEnabled: () => void }) {
  const { notify, reload } = useApp()
  const { state, again, stop } = useLocationPreview({ name, change: 'enable' })
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  if (state == null) return null
  const plan = state.at === 'ready' ? state.preview : null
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
    notify('ok', plan?.cannotWrite ? `“${name}”已启用，但现在还放不了新副本（${plan.cannotWrite}）。` : `“${name}”已启用，开始接收新数据${plan && plan.copy.count > 0 ? '，正在向它复制已有的数据' : ''}。`)
    onEnabled()
  }
  return <EnablePreviewDialog name={name} adding={adding} warning={warning} preview={state} busy={busy} error={error} onAgain={again} onStop={stop} onCancel={onCancel} onConfirm={() => void enable()} />
}
