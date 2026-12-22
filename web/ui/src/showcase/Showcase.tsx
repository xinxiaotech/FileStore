import { useEffect, useState, useSyncExternalStore } from 'react'
import { date, dateTime } from '../format'
import { NOW } from '../fixtures/locations'
import { filesystem } from '../fixtures/shell'
import { groups, resolve, search, type Story, type StoryGroup } from './groups'
import './showcase.css'

/**
 * 界面展示：把各个视图在各种状态下摆出来看。左边是目录，右边一次只显示一组；地址里带着组和故事。
 * 这里只有视图和示意数据，不取数据；点按钮只在页面底部记一行“触发了什么”。
 * 故事在 `groups/` 里，一组一个文件。开发时 `npm run dev`，打开 /showcase.html。不进正式构建。
 */

function useHash() {
  return useSyncExternalStore(
    (changed) => {
      window.addEventListener('hashchange', changed)
      return () => window.removeEventListener('hashchange', changed)
    },
    () => window.location.hash,
  )
}

/** 地址里的中文是转义过的，显示时还原；还原不了就照原样。 */
function readable(hash: string) {
  try {
    return decodeURIComponent(hash.slice(1))
  } catch {
    return hash.slice(1)
  }
}

function Item({ s, group, current }: { s: Story; group: string; current: boolean }) {
  return (
    <section id={s.id} className={current ? 'sc-story on' : 'sc-story'}>
      <h3><a href={`#${group}/${s.id}`}>{s.title}</a></h3>
      {s.desc && <p>{s.desc}</p>}
      <div className={s.bare ? 'sc-frame bare' : 'sc-frame'}>{s.el}</div>
    </section>
  )
}

function Directory({ shown, all, group, story, onGo }: { shown: StoryGroup[]; all: boolean; group?: string; story?: string; onGo: () => void }) {
  if (shown.length === 0) return <p className="sc-muted">没有符合的。</p>
  return (
    <ul>
      {shown.map((g) => (
        <li key={g.id}>
          <a className="sc-group" href={`#${g.id}`} aria-current={g.id === group && !story ? 'page' : undefined} onClick={onGo}>
            <b>{g.title}</b><span className="sc-muted">{g.stories.length}</span>
          </a>
          {(all || g.id === group) && (
            <ul>
              {g.stories.map((s) => (
                <li key={s.id}><a href={`#${g.id}/${s.id}`} aria-current={s.id === story ? 'page' : undefined} onClick={onGo}>{s.title}</a></li>
              ))}
            </ul>
          )}
        </li>
      ))}
    </ul>
  )
}

export function Showcase() {
  const hash = useHash()
  const { group, story } = resolve(hash)
  const [query, setQuery] = useState('')
  // 窄屏时目录收在按钮后面，选了之后收起；宽屏时一直显示。
  const [open, setOpen] = useState(false)
  const searching = query.trim() !== ''

  // 换了组从头看；地址里有故事就滚到它。
  useEffect(() => {
    if (story) document.getElementById(story)?.scrollIntoView()
    else window.scrollTo(0, 0)
    document.querySelector('.sc-side [aria-current]')?.scrollIntoView({ block: 'nearest' })
  }, [hash, story])

  return (
    <div className="sc">
      <aside className={open || searching ? 'sc-side open' : 'sc-side'}>
        <h1>界面展示</h1>
        <div className="sc-tools">
          <input type="search" aria-label="搜索故事" placeholder="搜索标题、说明或 id" value={query} onChange={(e) => setQuery(e.target.value)} />
          <button type="button" aria-expanded={open || searching} onClick={() => { setOpen(!(open || searching)); setQuery('') }}>目录</button>
        </div>
        <nav aria-label="目录">
          <Directory shown={search(query)} all={searching} group={group?.id} story={story} onGo={() => { setOpen(false); if (window.matchMedia('(max-width: 1199px)').matches) setQuery('') }} />
        </nav>
      </aside>
      <main data-group={group?.id} data-groups={JSON.stringify(groups.map((g) => ({ id: g.id, title: g.title, stories: g.stories.map((s) => s.id) })))}>
        {group ? (
          <>
            <h2>{group.title}</h2>
            <p className="sc-lead">示意数据，不连接服务。文件系统“{filesystem.name}”，示意时刻 {date(NOW)} {dateTime(NOW).slice(6)}（本地时间）。</p>
            {group.stories.length === 0 && <p>这一组还没有故事。</p>}
            {group.stories.map((s) => <Item key={s.id} s={s} group={group.id} current={s.id === story} />)}
          </>
        ) : (
          <p>没有“{readable(hash)}”这个组或故事，可能改了名字：在目录里找，或者搜索。</p>
        )}
      </main>
    </div>
  )
}
