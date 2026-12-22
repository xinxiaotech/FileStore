import { useState } from 'react'
import { daemon } from '../../fixtures/shell'
import { mountsConfigError, mountsData, mountsEmpty, mountsForbidden, mountsForeground, mountsMac, mountsPickerError, mountsPickerNotEmpty, mountsUnsupported, mountsWindows } from '../../fixtures/mounts'
import { MountsView } from '../../views/MountsView'
import type { MountsData } from '../../model/mounts'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

function MountsStory({ data, busy }: { data: MountsData; busy?: boolean }) {
  const [form, setForm] = useState(data.form)
  const [last, setLast] = useState('')
  return (
    <Framed active="mounts" daemon={{ ...daemon, mountCount: data.mounts.filter((m) => m.status === 'mounted').length }} last={last}>
      <MountsView data={{ ...data, form }} busy={busy} onForm={setForm} onMount={() => setLast('挂载')} onUnmount={(m) => setLast(`卸载：${m}`)} onRemount={(m) => setLast(`重新挂载：${m}`)} onForget={(m) => setLast(`清除记录：${m}`)} onAutoMount={(m, on) => setLast(`${on ? '勾上' : '取消'}自动挂载：${m}`)} onRefresh={() => setLast('刷新')} onPick={(n) => setLast(`选中：${n}`)} onOpen={(n) => setLast(`打开：${n}`)} onUp={() => setLast('上一级')} onMkdir={() => setLast('新建目录')} onChoose={() => setLast('用选中的作挂载点')} />
    </Framed>
  )
}

export default {
  id: 'mounts',
  title: '挂载',
  order: 160,
  stories: [
    { id: 'mnt-normal', title: '有四个挂载', desc: '一个被外部卸载；一个要自动挂载、常驻进程启动时没挂上（挂载点不在了），写明原因。两种都可以重新挂载或清除记录。每一行都可以勾选或取消自动挂载。', el: <MountsStory data={mountsData} /> },
    { id: 'mnt-config-error', title: '本机配置看不懂', desc: '记自动挂载的文件读不了或看不懂：常驻进程照常运行，启动时没有自动挂载；说明原因和怎么办，不能勾选自动挂载，那个文件不会被改写。', el: <MountsStory data={mountsConfigError} /> },
    { id: 'mnt-foreground', title: '前台运行的 mount', desc: '没有 serve，由前台运行的 mount 管理挂载：命令行上给的那个只在这次运行里有效，“自动挂载”不能勾选并说明原因；本机配置里记着的照常自动挂上。', el: <MountsStory data={mountsForeground} /> },
    { id: 'mnt-empty', title: '还没有挂载', desc: '', el: <MountsStory data={mountsEmpty} /> },
    { id: 'mnt-win', title: 'Windows', desc: '挂载点是盘符，没有“允许其他用户访问”。', el: <MountsStory data={mountsWindows} /> },
    { id: 'mnt-mac', title: 'macOS', desc: '失败原因里写的是 macFUSE。', el: <MountsStory data={mountsMac} /> },
    { id: 'mnt-busy', title: '正在挂载', desc: '请求发出去了，“挂载”不能再点。', el: <MountsStory data={mountsData} busy /> },
    { id: 'mnt-pick-notempty', title: '选中的目录不空', desc: '不空的目录不能作挂载点（挂上去会盖住里面原来的内容），“用选中的目录作挂载点”不可点，并说明原因。', el: <MountsStory data={mountsPickerNotEmpty} /> },
    { id: 'mnt-pick-error', title: '有个目录读不了', desc: '打开一个没有权限的目录：列表留在原来的目录，上面写明原因。', el: <MountsStory data={mountsPickerError} /> },
    { id: 'mnt-unsupported', title: '这个版本不能挂载', desc: '不带挂载功能的版本：说明原因和怎么办，提示可以改用 WebDAV；不显示挂载列表和表单。', el: <MountsStory data={mountsUnsupported} /> },
    { id: 'mnt-forbidden', title: '不允许从这里管理挂载', desc: '没有设置登录，页面又是从别的机器打开的：只有本机能管理挂载和浏览服务器上的目录。', el: <MountsStory data={mountsForbidden} /> },
  ],
} satisfies StoryGroup
