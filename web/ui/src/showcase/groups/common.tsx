import { useState } from 'react'
import { mixed, NOW } from '../../fixtures/locations'
import { connectionLost, notices } from '../../fixtures/fileOps'
import { notImplemented, NotImplementedHost } from '../../components/notImplemented'
import { DiscardDialog } from '../../components/Overlay'
import { NotImplementedDialog } from '../../views/NotImplementedDialog'
import { offlineNotice, photos2024 } from '../../fixtures/files'
import { InfoTip, LoadFailed, Loading, PageHead } from '../../views/parts'
import type { AppShellProps } from '../../views/AppShell'
import { FilesView } from '../../views/FilesView'
import { LocationsView } from '../../views/LocationsView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

/** 提示部件：收起、展开（靠左、靠右对齐）、较长的说明。 */
function InfoTipShowcase() {
  return (
    <div className="fs" style={{ padding: '20px 20px 150px', display: 'flex', flexDirection: 'column', gap: 36 }}>
      <div>收起：词的旁边有一个小“i”，点它、聚焦后回车、触屏点按都能展开。 <span className="chip warn"><i aria-hidden="true" />读不到 17</span><InfoTip label="读不到">所在的存储位置暂时读不到。</InfoTip></div>
      <div>展开，说明框靠左：<InfoTip label="待整理" defaultOpen>这一格的 slice 太多，或被后来的写入遮住的部分太多，整理之后读起来更快、占的空间更少。</InfoTip></div>
      <div style={{ textAlign: 'right' }}>展开，靠右（用在靠近右边缘的地方）：<InfoTip label="读不到" align="right" defaultOpen>这份副本所在的存储位置暂时读不到：离线、需要登录，或读取时出了错。没读到内容，就没法判断副本有没有问题，所以既不算无误，也不算有问题。让存储位置恢复后再核对。</InfoTip></div>
    </div>
  )
}

/** 页面外框的状态：连不上常驻进程、操作结果、读取中、读取失败。 */
function ShellStory({ state }: { state: 'lost' | 'notices' | 'loading' | 'failed' | 'menu' }) {
  const [last, setLast] = useState('')
  const [shown, setShown] = useState(notices)
  const shell: Partial<AppShellProps> =
    state === 'lost' ? { connection: connectionLost, onReconnect: () => setLast('重新连接') }
      : state === 'notices' ? { notices: shown, onDismiss: (id) => setShown(shown.filter((n) => n.id !== id)) }
      : state === 'menu' ? { defaultMenuOpen: true } : {}
  return (
    <Framed active={state === 'notices' ? 'files' : 'locations'} badges={{ locations: 1, tasks: 2 }} last={last} shell={shell}>
      {state === 'lost' && <LocationsView locations={mixed} now={NOW} onSelect={() => {}} onAction={(a) => setLast(a)} onAdd={() => setLast('添加存储位置')} onOpenRequirement={() => {}} onOpenPolicy={() => {}} onOpenSegments={() => {}} graceMs={5 * 60_000} onDeleteNow={noop} onDeleteWaiting={noop} />}
      {state === 'notices' && <FilesView path={['照片', '2024']} filter={{ query: '', problemsOnly: false }} onFilter={() => {}} entries={photos2024} offline={offlineNotice} onOpenDir={() => {}} onSelect={() => {}} onAction={(a) => setLast(a)} />}
      {(state === 'loading' || state === 'menu') && <div className="fs"><PageHead title="存储位置" lead="" /><Loading what="存储位置列表" /></div>}
      {state === 'failed' && <div className="fs"><PageHead title="存储位置" lead="" /><LoadFailed what="存储位置列表" error="服务返回 500：元数据库被另一个进程锁着（database is locked）。" onRetry={() => setLast('重试')} /></div>}
    </Framed>
  )
}

export default {
  id: 'common',
  title: '通用',
  order: 200,
  stories: [
    { id: 'shell-lost', title: '连不上服务', desc: '连续几次请求失败后，页面顶部说明连不上、数据停在什么时候，侧栏的状态变红；可以手动重新连接。页面内容照常显示（是旧的）。', el: <ShellStory state="lost" /> },
    { id: 'shell-notices', title: '操作结果', desc: '页面顶部列出刚做的操作的结果：成功的几秒后自己消失，失败的写明原因，留着直到关掉（点“关闭”试试）。', el: <ShellStory state="notices" /> },
    { id: 'shell-menu', title: '窄屏的菜单', desc: '把窗口缩到 900 像素以内看：左侧收成顶上的一条，写着现在在哪一页；要处理的事的件数在“菜单”上。这里是展开的样子。宽屏上左侧照常。', el: <ShellStory state="menu" /> },
    { id: 'page-loading', title: '读取中', desc: '', el: <ShellStory state="loading" /> },
    { id: 'page-load-failed', title: '读取失败', desc: '写明读的是什么、服务端给的原因，可以重试。', el: <ShellStory state="failed" /> },
    { id: 'dlg-ni', title: '未实现（带原因和替代做法）', desc: '点了后端还没有的操作时弹出，只说明现在做不了。', bare: true, el: <NotImplementedDialog feature="下线存储位置" reason="（这里写为什么还没有，示意文字）" alternative="（这里写现在能用的替代做法；没有就不写）" autoFocus={false} onClose={noop} /> },
    { id: 'dlg-ni-min', title: '未实现（只有功能名）', desc: '', bare: true, el: <NotImplementedDialog feature="编辑文件标签" autoFocus={false} onClose={noop} /> },
    { id: 'dlg-ni-live', title: '未实现（真实弹出）', desc: '点按钮会盖住整个页面弹出，点“知道了”、遮罩或按 Esc 关闭。真实界面里用 notImplemented(功能名, { reason, alternative }) 调用。', bare: true, el: <div className="fs"><div className="row"><button type="button" className="btn" onClick={() => notImplemented('下线存储位置', { reason: '（原因，示意文字）', alternative: '（替代做法，示意文字）' })}>下线</button><button type="button" className="btn" onClick={() => notImplemented('编辑文件标签')}>编辑标签</button><NotImplementedHost /></div></div> },
    { id: 'dlg-discard', title: '填过东西时按 Esc', desc: '先问一句再关，点对话框外面什么也不发生。“取消”按钮直接关。', bare: true, el: <DiscardDialog onKeep={noop} onDiscard={noop} /> },
    { id: 'part-infotip', title: '说明提示（小“i”）', desc: '用来解释界面里的状态词，触屏和键盘都能用：点一下展开，再点一下、按 Esc、点别处或焦点移走收起；鼠标移上去也会展开。不再只靠浏览器自带的悬停提示。文件详情里 tile 格子的说明（鼠标移上去立即显示）是另一种：格子太多，整个格子区共用一个说明框。', el: <InfoTipShowcase /> },
  ],
} satisfies StoryGroup
