import { useState } from 'react'
import { uploadsBusy, uploadsDone } from '../../fixtures/fileOps'
import { UploadPanel } from '../../views/FileDialogs'
import { detailFallback, detailNamesRemoved, detailOk, namesRemovedEntries, offlineNotice, photos2024 } from '../../fixtures/files'
import { LoadFailed } from '../../views/parts'
import { type BlobFixture, videoBlobs, videoEntries } from '../../fixtures/structure'
import type { UploadItem } from '../../model/fileOps'
import { type FileEntry, filterEntries } from '../../model/files'
import { FilesView } from '../../views/FilesView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

function FilesStory({ entries, selected, offline = true, path, uploads, failed }: { entries: FileEntry[]; selected?: string; offline?: boolean; path: string[]; uploads?: UploadItem[]; failed?: string }) {
  const [sel, setSel] = useState(selected)
  const [last, setLast] = useState('')
  const [filter, setFilter] = useState({ query: '', problemsOnly: false })
  return (
    <Framed active="files" last={last}>
      <FilesView
        path={path}
        filter={filter}
        onFilter={setFilter}
        entries={filterEntries(entries, filter)}
        placeholder={failed && <LoadFailed what={`目录 /${path.join('/')} `} error={failed} onRetry={() => setLast('重试')} />}
        selected={sel}
        detail={[detailOk, detailFallback, detailNamesRemoved].find((d) => d.name === sel)}
        offline={offline ? offlineNotice : undefined}
        onEnter={(n) => setLast(`进入目录：${n}`)}
        onOpenDir={(i) => setLast(`打开第 ${i} 层目录`)}
        onSelect={setSel}
        onAction={(a, n) => setLast(`${a}${n ? `：${n}` : ''}`)}
        uploads={uploads && (
          <UploadPanel
            items={uploads}
            onCancel={(id) => setLast(id === 'all' ? '取消全部上传' : `取消上传：${id}`)}
            onRetry={(id) => setLast(`重试：${id}`)}
            onResolve={() => setLast('打开同名文件的确认')}
            onClear={() => setLast('清除上传列表')}
          />
        )}
      />
    </Framed>
  )
}

/** 文件页：边栏里是摘要，下面有“查看完整详情”入口。 */
function FilesSummaryStory({ entries, blob }: { entries: FileEntry[]; blob: BlobFixture }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="files" last={last}>
      <FilesView
        path={['视频']}
        entries={entries}
        selected={blob.detail.name}
        detail={blob.detail}
        filter={{ query: '', problemsOnly: false }}
        onFilter={() => {}}
        onOpenDetail={() => setLast('打开完整详情页')}
        onOpenDir={() => {}}
        onSelect={() => {}}
        onAction={(a) => setLast(a)}
      />
    </Framed>
  )
}

export default {
  id: 'files',
  title: '文件',
  order: 30,
  stories: [
    { id: 'files-plain', title: '没有选中、没有离线数据', desc: '只看列表。', el: <FilesStory entries={photos2024.filter((e) => e.health.state === 'ok')} offline={false} path={['照片', '2024']} /> },
    { id: 'files-detail', title: '选中一个文件', desc: '放置状态、副本所在的存储位置、策略来源；目录里有离线数据时顶部有提示。', el: <FilesStory entries={photos2024} selected="IMG_2041.CR3" path={['照片', '2024']} /> },
    { id: 'files-fallback', title: '选中一个有备用副本的文件', desc: '设置了备用存储位置 media=ssd：外置盘 WD-8T 离线时写入，第二份临时放在内置 SSD 上。副本列表里标“备用”，保底份数下面说明为什么、什么时候淘汰。', el: <FilesStory entries={photos2024} selected="IMG_2045.CR3" path={['照片', '2024']} /> },
    { id: 'files-names-removed', title: '已达成，但还点名着已移除的存储位置', desc: '条目只要一份、点名的两个里有一个被强制移除了：剩下的那个上有，份数够就是已达成；另外提示到放置策略页去掉或换掉它。', el: <FilesStory entries={namesRemovedEntries} selected="扫描件.pdf" offline={false} path={['照片', '2024']} /> },
    { id: 'files-dir', title: '选中一个目录', desc: '目录可以打开、改名、移动、删除，也从这里进入它的新文件规则。', el: <FilesStory entries={photos2024} selected="春节" offline={false} path={['照片', '2024']} /> },
    { id: 'files-summary', title: '边栏摘要和“查看完整详情”入口', desc: '存储结构不放在边栏里，边栏只留摘要和一个进入完整详情页的链接。', el: <FilesSummaryStory entries={videoEntries} blob={videoBlobs['婚礼-4K.mov']} /> },
    { id: 'files-empty', title: '空目录', desc: '', el: <FilesStory entries={[]} offline={false} path={['照片', '2025']} /> },
    { id: 'files-load-failed', title: '读取目录失败', desc: '例如刷新时这个目录已经被删掉。路径和页头照常显示，可以从路径走到上级目录；读取中也是在同一个地方显示。', el: <FilesStory entries={[]} offline={false} path={['照片', '2022']} failed="/照片/2022：不存在" /> },
    { id: 'files-uploading', title: '上传中', desc: '上传队列在页头下面：每个文件的进度；同名的先停下，等用户选覆盖还是跳过；失败的写明原因（这里是凑不够保底份数），可以重试。切到别的页面照常上传，关掉网页会中断。', el: <FilesStory entries={photos2024} path={['照片', '2024']} uploads={uploadsBusy} /> },
    { id: 'files-upload-done', title: '上传结束，有一个失败', desc: '全部结束后可以清除列表；失败的说明没有改动任何文件。', el: <FilesStory entries={photos2024} offline={false} path={['照片', '2024']} uploads={uploadsDone} /> },
  ],
} satisfies StoryGroup
