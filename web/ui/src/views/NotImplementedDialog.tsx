import { Dialog, Pending } from './parts'

/**
 * 点了一个后端还没有的操作时的提示。只说明“这件事现在做不了”，不假装成功。
 * autoFocus：默认聚焦“知道了”；展示页里静态摆放时关掉，免得页面加载时滚动到这里。
 * reason：为什么还没有（可省）；alternative：现在可以怎么做（可省）。
 */
export function NotImplementedDialog(p: { feature: string; reason?: string; alternative?: string; autoFocus?: boolean; onClose: () => void }) {
  return (
    <Dialog
      title={p.feature}
      tag={<Pending>尚未实现</Pending>}
      foot={<button type="button" className="btn primary" autoFocus={p.autoFocus ?? true} onClick={p.onClose}>知道了</button>}
    >
      <div>这个功能还没有实现，现在点它不会有任何效果。</div>
      {p.reason && <div className="muted">{p.reason}</div>}
      {p.alternative && <div>现在可以：{p.alternative}</div>}
    </Dialog>
  )
}
