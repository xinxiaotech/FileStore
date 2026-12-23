import { useState } from 'react'
import { NOW } from '../../fixtures/locations'
import { type BlobFixture, photoBlobs, quarantinedBlob, videoBlobs } from '../../fixtures/structure'
import { firstWritten } from '../../model/structure'
import { FileDetailView } from '../../views/FileDetailView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

/** 单独的文件详情页：选中的 tile 由这里记着，数据来自示意数据。 */
function FileDetailStory({ blob, firstTile }: { blob: BlobFixture; firstTile?: number }) {
  const [tile, setTile] = useState<number | undefined>(firstTile ?? firstWritten(blob.detail.structure!))
  const [last, setLast] = useState('')
  return (
    <Framed active="files" last={last}>
      <FileDetailView
        detail={blob.detail}
        tile={tile == null ? undefined : blob.tile(tile)}
        onSelectTile={setTile}
        now={NOW}
        onBack={() => setLast('返回文件列表')}
        onAction={(a) => setLast(a)}
      />
    </Framed>
  )
}

export default {
  id: 'file-detail',
  title: '文件详情页',
  order: 50,
  stories: [
    { id: 'fd-small', title: '小文件', desc: '左边基本信息，右边存储结构。1 个 tile；点格子看 slice，点 slice 看 object。', el: <FileDetailStory blob={photoBlobs['IMG_2044.CR3']} /> },
    { id: 'fd-pano', title: '待整理，且一部分 object 在离线的盘上', desc: '第 2 个 tile 同时是“待整理”和“部分可读”：格子右上角橙色，填充一半蓝一半红；slice 里红色的条是副本都离线的。', el: <FileDetailStory blob={photoBlobs['全景.jpg']} firstTile={1} /> },
    { id: 'fd-video', title: '大文件：640 个 tile 一格一个', desc: '预选的是第 480 格：待整理而且全部不可读。其余各段：96–110 待整理；300–329 不可读；560–579 部分可读；末尾没写过。', el: <FileDetailStory blob={videoBlobs['婚礼-4K.mov']} firstTile={480} /> },
    { id: 'fd-quarantined', title: '有被隔离的副本', desc: '选中的 object 在网盘上有一份被隔离的副本（检查时发现损坏）：列在算数的副本后面，标“已隔离”和原因、隔离了多久；它不算数，读取不用，在任务页确认后删除。', el: <FileDetailStory blob={quarantinedBlob} /> },
    { id: 'fd-vm', title: '稀疏的大文件', desc: '虚拟机磁盘，大半没写过（虚线空框）。', el: <FileDetailStory blob={videoBlobs['win10.qcow2']} /> },
    { id: 'fd-huge', title: '超大文件：1 TiB，16384 个 tile', desc: '超过一屏能铺开的上限，一格代表一组 tile；点一组再展开。', el: <FileDetailStory blob={videoBlobs['备份-2023.img']} /> },
  ],
} satisfies StoryGroup
