import { InfoTip } from './parts'

/** 几种维护各做什么：概览和任务页里这几个词第一次出现的地方都用它，说法一样。 */
export function MaintainTip({ align }: { align?: 'left' | 'right' }) {
  return (
    <InfoTip label="调和、整理、回收各做什么" align={align}>
      <b>调和</b>：让每个 object 的副本符合放置策略，缺的补上，够了之后移除多余的。<br />
      <b>整理</b>：把反复改写留下的零碎 object 合并成完整的。<br />
      <b>回收</b>：删掉已经不用、过了宽限期的旧数据，腾出空间。
    </InfoTip>
  )
}
