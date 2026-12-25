import { useState } from 'react'
import { segmentsHealthy, segmentsWithDamage } from '../../fixtures/segments'
import type { SegmentInfo } from '../../model/segments'
import { SegmentsView } from '../../views/SegmentsView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

function SegmentsStory({ segments }: { segments: SegmentInfo[] }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="locations" badges={{}} last={last}>
      <SegmentsView location="照片盘" segments={segments} onBack={() => setLast('回到存储位置')} />
    </Framed>
  )
}

export default {
  id: 'segments',
  title: '段文件',
  order: 72,
  stories: [
    { id: 'seg-healthy', title: '都是好的', desc: '总览，和一个个列出来的：正在动的在前，一次列 100 个。', el: <SegmentsStory segments={segmentsHealthy} /> },
    { id: 'seg-damaged', title: '有坏的', desc: '先说有几个坏了、怎么办；坏的排在最前面，写明坏在哪里；整个读不懂的不知道大小。', el: <SegmentsStory segments={segmentsWithDamage} /> },
    { id: 'seg-empty', title: '还没有段文件', desc: '刚添加，还没有写过。', el: <SegmentsStory segments={[]} /> },
  ],
} satisfies StoryGroup
