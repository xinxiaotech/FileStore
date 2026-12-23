import { useState } from 'react'
import { failText } from '../api'
import { deleteNow, startedHere } from '../api/tasks'
import { useApp } from '../app'
import { DeleteNowDialog } from '../views/PendingDelete'
import { Overlay } from './Overlay'

/** 确认“现在就删”并开始一次回收。location 是存储位置的名字，不给时是全部在线的。 */
export function DeleteNow({ location, count, onClose, onStarted }: { location?: string; count: number; onClose: () => void; onStarted?: () => void }) {
  const { notify, reload } = useApp()
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const confirm = () => {
    setBusy(true)
    setError(undefined)
    deleteNow(location).then(
      (s) => {
        startedHere.add(s.id)
        notify('ok', s.queued ? '删旧数据排在正在做的回收后面，等它结束就开始；进度和结果在任务页。' : '已经开始删旧数据，进度和结果在任务页。')
        reload()
        onStarted?.()
        onClose()
      },
      (e: unknown) => {
        setBusy(false)
        setError(failText('没能开始', e))
      },
    )
  }
  return <Overlay onClose={onClose}><DeleteNowDialog location={location} count={count} busy={busy} error={error} onCancel={onClose} onConfirm={confirm} /></Overlay>
}
