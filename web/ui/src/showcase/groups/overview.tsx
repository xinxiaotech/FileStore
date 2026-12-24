import { useState } from 'react'
import { daemonNoWebdav } from '../../fixtures/shell'
import { NOW } from '../../fixtures/locations'
import { overviewBackFailed, overviewBusy, overviewCalm, overviewFresh, overviewReachable } from '../../fixtures/overview'
import type { OverviewData } from '../../model/overview'
import type { DaemonInfo, PageId } from '../../model/shell'
import { OverviewView } from '../../views/OverviewView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

function OverviewStory({ data, badges, daemon: dm }: { data: OverviewData; badges?: Partial<Record<PageId, number>>; daemon?: DaemonInfo }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="overview" badges={badges} daemon={dm} last={last}>
      <OverviewView
        data={data}
        now={NOW}
        onGo={(p) => setLast(`去 ${p}`)}
        onUpload={() => setLast('上传文件')}
        onAddLocation={() => setLast('添加存储位置')}
        onBackup={() => setLast('立即备份')}
      />
    </Framed>
  )
}

export default {
  id: 'overview',
  title: '概览',
  order: 20,
  stories: [
    { id: 'ov-fresh', title: '刚创建', desc: '只有一个存储位置，提示文件只有一份副本。', el: <OverviewStory data={overviewFresh} daemon={daemonNoWebdav} /> },
    { id: 'ov-reachable', title: '离线的盘接回来了', desc: '又能访问了，过一会儿自动上线：说约多久，不用做什么；按钮直接到这个存储位置，不想等可以上线。', el: <OverviewStory data={overviewReachable} /> },
    { id: 'ov-back-failed', title: '接回来了，自动上线失败', desc: '又能访问了，但接入不了（例如接回来的盘成了只读）：说原因和约多久后再试，不说“不用做什么”。', el: <OverviewStory data={overviewBackFailed} /> },
    { id: 'ov-short', title: '要两份，只有一个存储位置能放', desc: '持久副本都不够，后台也补不齐：写按现在的存储位置补不齐，不说等后台补齐。', el: <OverviewStory data={{ ...overviewFresh, quickStart: null, shortObjectCount: 37, shortBytes: 212 * 1024 * 1024, unfillableObjectCount: 37 }} daemon={daemonNoWebdav} /> },
    { id: 'ov-uncounted', title: '没有数出来', desc: '元数据库读着出错时，数出来的几个数没有：说没有数出来，不显示成零。', el: <OverviewStory data={{ ...overviewCalm, cacheOnlyBytes: null, shortObjectCount: null, shortBytes: null, unfillableObjectCount: null }} /> },
    { id: 'ov-calm', title: '一切正常', desc: '快速开始已收起，没有待处理的事。', el: <OverviewStory data={overviewCalm} /> },
    { id: 'ov-busy', title: '有需要处理的事', desc: '离线、登录过期、触到保留空间、一个存储位置暂停了自动修复、检查发现损坏（已自动隔离）、副本要求还点名着已经移除的存储位置。快速开始的几步都做完了，已收起。', el: <OverviewStory data={overviewBusy} badges={{ locations: 3, policy: 1, tasks: 2 }} /> },
  ],
} satisfies StoryGroup
