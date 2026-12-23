import { NewMountDirDialog, UnmountDialog } from '../../views/MountsView'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

export default {
  id: 'mount-dialogs',
  title: '访问方式 · 对话框',
  order: 170,
  stories: [
    { id: 'dlg-unmount', title: '卸载前确认', desc: '', bare: true, el: <UnmountDialog mountpoint="/mnt/build" host="nas-home" onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-unmount-auto', title: '卸载一个自动挂载的挂载', desc: '卸载之后它的自动挂载记录一起去掉，常驻进程下次启动时不再挂它。', bare: true, el: <UnmountDialog mountpoint="/mnt/filestore" host="nas-home" autoMount onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-unmount-failed', title: '卸载：挂载点正忙', desc: '对话框留着，关掉占用它的程序后可以再点。', bare: true, el: <UnmountDialog mountpoint="/mnt/build" host="nas-home" error="没有卸载：/mnt/build 正忙，有程序在里面" onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-mount-mkdir', title: '选挂载点时新建目录', desc: '建在服务器上正在浏览的目录里；名字为空、含分隔符、和已有的重名时不能新建。', bare: true, el: <NewMountDirDialog host="nas-home" parent="/mnt" siblings={['filestore', 'build', 'archive', 'backup-old']} onCancel={noop} onCreate={noop} /> },
  ],
} satisfies StoryGroup
