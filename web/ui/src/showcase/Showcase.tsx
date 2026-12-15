import { useState, type ReactNode } from 'react'
import { daemon, filesystem, nav } from '../fixtures/shell'
import { NOW, healthy, mixed, none, oldDisk, readOnly, wd8t } from '../fixtures/locations'
import { ACTION_LABEL, type LocationAction, type LocationInfo } from '../model/location'
import { AppShell } from '../views/AppShell'
import { ForceRemoveDialog, TakeOfflineDialog } from '../views/LocationDialogs'
import { LocationsView } from '../views/LocationsView'

/**
 * 界面展示：把各个视图在各种状态下摆出来看。
 * 这里只有视图和示意数据，不取数据；点按钮只在页面底部记一行“触发了什么”。
 * 开发时 `npm run dev`，打开 /showcase.html。不进正式构建。
 */

function Story({ id, title, desc, children }: { id: string; title: string; desc: string; children: ReactNode }) {
  return (
    <section id={id} style={{ marginBottom: 40 }}>
      <h2 style={{ margin: '0 0 4px', fontSize: 16 }}>{title}</h2>
      <p style={{ margin: '0 0 12px', color: '#5a6169', fontSize: 13 }}>{desc}</p>
      <div style={{ background: '#f4f4f0', border: '1px dashed #c9cac3', borderRadius: 12, padding: 24 }}>{children}</div>
    </section>
  )
}

function LocationsStory({ locations, first }: { locations: LocationInfo[]; first?: string }) {
  const [sel, setSel] = useState(first)
  const [last, setLast] = useState('')
  return (
    <AppShell fs={filesystem} nav={nav({ locations: 3, tasks: 1 })} active="locations" daemon={daemon} onNavigate={(id) => setLast(`切换到：${id}`)}>
      <LocationsView
        locations={locations}
        selectedId={sel}
        now={NOW}
        onSelect={setSel}
        onAction={(a: LocationAction, l) => setLast(`${ACTION_LABEL[a]}：${l.name}`)}
        onAdd={() => setLast('添加存储位置')}
      />
      <p className="muted" style={{ marginTop: 12 }}>触发：{last || '（点一个按钮试试）'}</p>
    </AppShell>
  )
}

const noop = () => {}

const stories = [
  { id: 'loc-mixed', title: '存储位置：各种状态都有', desc: '离线、需要处理、排空中、待启用、触到保留空间；选中的是离线的盘。', el: <LocationsStory locations={mixed} first={wd8t.id} /> },
  { id: 'loc-draining', title: '存储位置：排空中', desc: '有进度；可以取消排空。', el: <LocationsStory locations={mixed} first={oldDisk.id} /> },
  { id: 'loc-healthy', title: '存储位置：全部正常', desc: '没有任何需要处理的事。', el: <LocationsStory locations={healthy} first={healthy[1].id} /> },
  { id: 'loc-readonly', title: '存储位置：只读与降级', desc: '意图只读、设备本身只读、访问变慢。', el: <LocationsStory locations={readOnly} first={readOnly[2].id} /> },
  { id: 'loc-empty', title: '存储位置：还没有任何存储位置', desc: '刚创建的文件系统。', el: <LocationsStory locations={none} /> },
  {
    id: 'dlg-offline', title: '对话框：下线前的检查（有唯一副本）', desc: '列出下线后读不到的数据，确认后才能继续。',
    el: <TakeOfflineDialog l={wd8t} affected={[{ what: '/照片/原片/…', files: 612, bytes: 4.1 * 1024 ** 3 }, { what: '受保护的缓存副本', files: 3, bytes: 12 * 1024 ** 2 }]} onCancel={noop} onConfirm={noop} />,
  },
  { id: 'dlg-offline-safe', title: '对话框：下线前的检查（没有风险）', desc: '数据在别处都有副本。', el: <TakeOfflineDialog l={healthy[1]} affected={[]} onCancel={noop} onConfirm={noop} /> },
  { id: 'dlg-force', title: '对话框：强制移除', desc: '要输入名称并再确认一次，避免被随手点掉。', el: <ForceRemoveDialog l={wd8t} onCancel={noop} onConfirm={noop} /> },
]

export function Showcase() {
  return (
    <div style={{ font: '14px/1.55 "Noto Sans SC", Inter, system-ui, sans-serif', color: '#1d2227', maxWidth: 1180, margin: '0 auto', padding: '32px 24px' }}>
      <h1 style={{ margin: '0 0 6px' }}>界面展示</h1>
      <p style={{ margin: '0 0 16px', color: '#5a6169' }}>各视图在各种状态下的样子。示意数据，不连接服务。</p>
      <nav aria-label="目录" style={{ display: 'flex', flexWrap: 'wrap', gap: 12, marginBottom: 28 }}>
        {stories.map((s) => (
          <a key={s.id} href={`#${s.id}`} style={{ color: '#1b5e7a' }}>{s.title}</a>
        ))}
      </nav>
      {stories.map((s) => (
        <Story key={s.id} id={s.id} title={s.title} desc={s.desc}>{s.el}</Story>
      ))}
    </div>
  )
}

