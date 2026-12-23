import { useState } from 'react'
import { daemon } from '../../fixtures/shell'
import { mountsConfigError, mountsData, mountsEmpty, mountsForbidden, mountsForeground, mountsExposed, mountsMac, mountsNetwork, mountsPickerError, mountsPickerNotEmpty, mountsLocalAnyHost, mountsProxy, mountsProxyExposed, mountsUnsupported, mountsWindows } from '../../fixtures/mounts'
import { MountsView, type MountsViewProps } from '../../views/MountsView'
import type { MountsData } from '../../model/mounts'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

function MountsStory({ data, ...p }: { data: MountsData } & Pick<MountsViewProps, 'busy' | 'error' | 'webdavBusy' | 'webdavError' | 'defaultFormOpen'>) {
  const [form, setForm] = useState(data.form)
  const [last, setLast] = useState('')
  return (
    <Framed active="mounts" daemon={{ ...daemon, web: data.access.listen, webdav: data.access.webdav.on ? '/dav/' : null, mountCount: data.mounts.filter((m) => m.status === 'mounted').length }} last={last}>
      <MountsView data={{ ...data, form }} {...p} onWebdav={(on) => setLast(on ? '打开 WebDAV' : '关闭 WebDAV')} onForm={setForm} onMount={() => setLast('挂载')} onUnmount={(m) => setLast(`卸载：${m}`)} onRemount={(m) => setLast(`重新挂载：${m}`)} onForget={(m) => setLast(`清除记录：${m}`)} onAutoMount={(m, on) => setLast(`${on ? '勾上' : '取消'}自动挂载：${m}`)} onRefresh={() => setLast('刷新')} onPick={(n) => setLast(`选中：${n}`)} onOpen={(n) => setLast(`打开：${n}`)} onUp={() => setLast('上一级')} onMkdir={() => setLast('新建目录')} onChoose={() => setLast('用选中的作挂载点')} />
    </Framed>
  )
}

export default {
  id: 'mounts',
  title: '访问方式',
  order: 160,
  stories: [
    { id: 'mnt-normal', title: '有四个挂载', desc: '一个被外部卸载；一个要自动挂载、常驻进程启动时没挂上（挂载点不在了），写明原因。两种都可以重新挂载或清除记录。每一行都可以勾选或取消自动挂载。新建挂载的表单收着，下面是 WebDAV 和网页。', el: <MountsStory data={mountsData} /> },
    { id: 'mnt-config-error', title: '本机配置看不懂', desc: '记自动挂载的文件读不了或看不懂：常驻进程照常运行，启动时没有自动挂载；说明原因和怎么办，不能勾选自动挂载，那个文件不会被改写。', el: <MountsStory data={mountsConfigError} /> },
    { id: 'mnt-foreground', title: '前台运行的 mount', desc: '没有 serve，由前台运行的 mount 管理挂载：命令行上给的那个只在这次运行里有效，“自动挂载”不能勾选并说明原因；本机配置里记着的照常自动挂上。', el: <MountsStory data={mountsForeground} /> },
    { id: 'mnt-empty', title: '还没有挂载', desc: '', el: <MountsStory data={mountsEmpty} /> },
    { id: 'mnt-failed', title: '没有挂上', desc: '原因写在“挂载”按钮上面，填的都还在。', el: <MountsStory data={mountsData} defaultFormOpen error="挂载失败：挂载点 /mnt/archive 不是空目录" /> },
    { id: 'acc-network', title: '能从网络上连，有登录', desc: '写明谁能连、要登录、地址没有加密，和各系统怎么连。', el: <MountsStory data={mountsNetwork} /> },
    { id: 'acc-proxy', title: '在 HTTPS 代理后面', desc: '服务只监听本机，页面是经代理打开的。WebDAV 由启动参数打开，也记在了这台机器上。', el: <MountsStory data={mountsProxy} /> },
    { id: 'acc-exposed', title: '能从网络上连，没有登录', desc: '顶上用红色说明有什么危险、怎么办。', el: <MountsStory data={mountsExposed} /> },
    { id: 'acc-proxy-exposed', title: '经代理能连到，没有登录', desc: '服务只监听本机，但页面是经代理打开的：代理放进来的谁都能用，同样用红色说明。', el: <MountsStory data={mountsProxyExposed} /> },
    { id: 'acc-local-any-host', title: '只监听本机，放开了用别的地址打开', desc: '为代理准备的设置，没有登录：页面在本机打开，看不出有没有代理，照实说前面有代理时会怎样。', el: <MountsStory data={mountsLocalAnyHost} /> },
    { id: 'acc-webdav-failed', title: 'WebDAV 没有打开', desc: '开关记不进本机配置，所以没有打开，写明原因。', el: <MountsStory data={mountsEmpty} webdavError="没有打开：写本机配置 /home/user/.config/filestore/mounts/fs-3f9a6c1e2b7d4a50.txt 失败：No space left on device (os error 28)" /> },
    { id: 'mnt-win', title: 'Windows', desc: '挂载点是盘符，没有“允许其他用户访问”。', el: <MountsStory data={mountsWindows} /> },
    { id: 'mnt-mac', title: 'macOS', desc: '失败原因里写的是 macFUSE。', el: <MountsStory data={mountsMac} /> },
    { id: 'mnt-busy', title: '正在挂载', desc: '请求发出去了，“挂载”不能再点。', el: <MountsStory data={mountsData} busy defaultFormOpen /> },
    { id: 'mnt-pick-notempty', title: '选中的目录不空', desc: '不空的目录不能作挂载点（挂上去会盖住里面原来的内容），“用选中的目录作挂载点”不可点，并说明原因。', el: <MountsStory data={mountsPickerNotEmpty} defaultFormOpen /> },
    { id: 'mnt-pick-error', title: '有个目录读不了', desc: '打开一个没有权限的目录：列表留在原来的目录，上面写明原因。', el: <MountsStory data={mountsPickerError} defaultFormOpen /> },
    { id: 'mnt-unsupported', title: '这个版本不能挂载', desc: '不带挂载功能的版本：说明原因和怎么办，指到下面的 WebDAV；不显示挂载列表和表单。', el: <MountsStory data={mountsUnsupported} /> },
    { id: 'mnt-forbidden', title: '不允许从这里管理挂载', desc: '没有设置登录，页面又是从别的机器打开的：只有本机能管理挂载、开关 WebDAV 和浏览服务器上的目录。服务又放开了用别的地址打开，顶上用红色说明。', el: <MountsStory data={mountsForbidden} /> },
  ],
} satisfies StoryGroup
