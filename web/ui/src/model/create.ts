/** 创建文件系统页用的数据。 */

const MiB = 1024 * 1024

/** 可选的 tile 大小：label 是给人看的写法，也是表单里存的值；bytes 是提交给接口的字节数。第一个是默认。 */
export const TILE_SIZES = [
  { label: '64 MiB', bytes: 64 * MiB },
  { label: '16 MiB', bytes: 16 * MiB },
  { label: '256 MiB', bytes: 256 * MiB },
] as const
