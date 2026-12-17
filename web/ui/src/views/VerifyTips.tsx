import { InfoTip } from './parts'

/** “接入不上”的说明：核对状态出现这个词的地方都放一个。 */
export function UnreachableTip({ align }: { align?: 'left' | 'right' }) {
  return (
    <InfoTip label="接入不上" align={align}>
      这份副本所在的存储位置暂时读不到：离线、需要登录，或读取时出了错。没读到内容，就没法判断副本有没有问题，所以既不算无误，也不算有问题。让存储位置恢复后再核对。
    </InfoTip>
  )
}
