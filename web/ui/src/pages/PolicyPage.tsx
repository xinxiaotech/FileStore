import type { ReactNode } from 'react'
import { getPolicy, type CurrentPolicy } from '../api/policy'
import { span } from '../format'
import { useLoad } from '../hooks'
import { Card, Kv, LoadFailed, Loading, Note, PageHead, Pending } from '../views/parts'

const mono = (s: string) => <span className="mono">{s}</span>

/** 缓存放在哪里的说法；选择器为空是任意存储位置。 */
const cacheText = (selector: string) => (selector ? <>放在标签符合 {mono(selector)} 的存储位置上</> : '放在任意存储位置上')

/** 现在生效的策略，一项一句话。 */
function policyRows(p: CurrentPolicy): [ReactNode, ReactNode][] {
  const hasCache = p.readCache != null || p.writeCache != null
  const unused = p.writeCache != null ? <span className="muted">（配了写缓存，这一项现在不起作用）</span> : null
  return [
    ['持久副本', p.copies === 0 ? '每个 object 在每个存储位置上各存一份' : `每个 object 存 ${p.copies} 份`],
    ['分散', p.spread ? <>标签 {mono(p.spread)} 取值相同的存储位置至多放一份</> : '不要求：几份副本放在哪几个存储位置上都可以'],
    ['写入时', <span key="w">{p.writeFirst === 'all' ? '同时把全部份数写好' : `先同时写 ${p.writeFirst} 份，其余的在后台补齐`} {unused}</span>],
    ['保底份数', <span key="m">{p.writeAtLeast === 'all' ? '全部份数都写成，写入才算成功' : `同时写成的少于 ${p.writeAtLeast} 份时，写入失败`} {unused}</span>],
    ['读缓存', p.readCache == null ? '不建' : cacheText(p.readCache)],
    ['写缓存', p.writeCache == null ? '不用' : cacheText(p.writeCache)],
    ...(hasCache ? [['缓存有效期', `${span(p.cacheTtl * 1000)}，从最后一次读取起算；过期的缓存副本会被淘汰`] as [ReactNode, ReactNode]] : []),
  ]
}

/**
 * 放置策略页的占位。重做后的放置策略页（views/PolicyView）描述的是新的放置策略，后端还没有；
 * 在它做出来之前，这里只读地显示现在生效的策略，不提供修改。
 */
export function PolicyPage() {
  const policy = useLoad(getPolicy, [], 10_000)
  return (
    <div className="fs">
      <PageHead title="放置策略" lead="每个文件存几份、放在哪些存储位置上、怎么用缓存。" />
      <div className="stack">
        <Note kind="info">
          <Pending state="未实现" /> 这一页会随新的放置策略一起做出来：按文件标签给文件绑定策略，用副本要求描述副本放在哪些存储位置上，给目录设新文件规则。
          在那之前，整个文件系统用同一个策略，下面是现在生效的。要修改，在运行服务的机器上用命令行 {mono('filestore fs policy')}（例如 {mono('filestore fs policy --copies 2 --spread disk')}；{mono('filestore fs policy --help')} 列出全部选项），运行中的服务会重新读取，不用重启。
        </Note>
        {policy.data ? (
          <Card title="现在生效的策略" right={<span className="muted">整个文件系统一个策略，只读</span>}>
            <Kv label={96} rows={policyRows(policy.data)} />
          </Card>
        ) : policy.error ? (
          <LoadFailed what="现在生效的策略" error={policy.error} onRetry={policy.reload} />
        ) : (
          <Loading what="现在生效的策略" />
        )}
      </div>
    </div>
  )
}
