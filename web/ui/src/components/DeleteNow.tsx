import { deleteNow, startedHere } from '../api/tasks'
import { useApp } from '../app'
import { DeleteNowDialog } from '../views/PendingDelete'
import { Overlay } from './Overlay'
import { useSubmit } from './useSubmit'

/** 确认“现在就删”并开始一次回收。location 是存储位置的名字，不给时是全部在线的。until：列出来的里最晚的到期时间，只删到这时为止的。 */
export function DeleteNow({ location, count, until, onClose, onStarted }: { location?: string; count: number; until: number; onClose: () => void; onStarted?: () => void }) {
  const { notify, reload } = useApp()
  const sent = useSubmit()
  const confirm = () => {
    if (sent.sending.current) return
    sent.submit(deleteNow(until, location), '没能开始', (s, shown) => {
      startedHere.add(s.id)
      notify('ok', s.queued ? '删旧数据排在正在做的回收后面，等它结束就开始；进度和结果在任务页。' : '已经开始删旧数据，进度和结果在任务页。')
      reload()
      onStarted?.()
      if (shown) onClose()
    })
  }
  return <Overlay onClose={onClose}><DeleteNowDialog location={location} count={count} busy={sent.busy} error={sent.error} onCancel={onClose} onConfirm={confirm} /></Overlay>
}
