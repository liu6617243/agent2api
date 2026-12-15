/**
 * 代理内核（mihomo sidecar）的导入/状态**共用形态**。
 *
 * 桌面岛与手机端都要做「选一个本地文件 → base64 上传 → 轮询进度」这套动作，
 * 两边的后端字段名、大小上限、可接受扩展名必须完全一致 —— 所以类型与几个
 * 纯函数放在 ui-shared，两边各自只写自己的界面。
 *
 * 字段名与 `core::sub_kernel::status_json()` 一一对应（那是唯一真身）。
 */

export type KernelImportProgress = {
  id: string
  active: boolean
  state: 'idle' | 'queued' | 'checking' | 'installing' | 'starting' | 'done' | 'error'
  error?: string | null
  startError?: string | null
  saved?: boolean
}

export type KernelImportInput = {
  dir?: string
  fileB64?: string
  path?: string
  replace?: boolean
}

export type KernelImportStatus = {
  installed: boolean
  /**
   * 当前**可安装**的版本（查到上游就是官方最新版，查不到是内置基线）。
   * 后端 `status_json` 里它可能为 null（不支持的平台），所以这里放宽成可空 ——
   * 界面一律用 `|| '—'` 兜住，别假定它一定有值。
   */
  version?: string | null
  installedVersion?: string | null
  /** `version` 的来源：true = 上游 API 实时查到；false = 静态基线兜底 */
  versionFromUpstream?: boolean | null
  /** 上游查到的最新版 */
  upstreamVersion?: string | null
  /** 最近一次查上游失败的原因（成功为 null） */
  versionCheckError?: string | null
  platform?: string
  arch?: string
  asset?: string | null
  binaryName?: string
  downloadUrl?: string | null
  releaseUrl?: string
  sha256?: string | null
  maxImportBytes?: number
  kernelDir: string
  kernelDirDefault?: string
  running: boolean
  halted?: boolean
  lastError?: string | null
  installBusy?: boolean
  import?: KernelImportProgress
}

/**
 * 是不是一个绝对路径。
 *
 * 只认三种形态：盘符（`C:\` / `C:/`）、UNC（`\\server\share`）、POSIX（`/`）。
 * 相对路径一律拒绝 —— 内核进程的工作目录不由我们决定，相对路径会指到
 * 用户想不到的地方，报错时也没法解释。
 */
export function absoluteKernelPath(value: string): boolean {
  return /^[A-Za-z]:[\\/]/.test(value) || value.startsWith('\\\\') || value.startsWith('/')
}

/** 单个内核文件的大小上限（后端给了就用后端的，没给按 128MB）。 */
export function kernelFileLimit(status: KernelImportStatus | null | undefined): number {
  const limit = Number(status?.maxImportBytes)
  return Number.isFinite(limit) && limit > 0 ? limit : 128 * 1024 * 1024
}

/**
 * 文件选择框的 `accept`。
 *
 * Windows 的官方产物是 zip（内含 mihomo.exe），也允许直接选 exe；其余平台
 * 是裸二进制、没有可写的扩展名 —— 返回空串让系统不筛（`accept=""` 等于不限制）。
 */
export function kernelFileAccept(status: KernelImportStatus | null | undefined): string {
  return status?.platform === 'windows' ? '.zip,.exe' : ''
}

/** 读成 base64（去掉 `data:...;base64,` 前缀）。取消时抛 AbortError。 */
export function readKernelFile(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onload = () => {
      const data = String(reader.result || '')
      const start = data.indexOf('base64,')
      if (start < 0) { reject(new Error('文件读取失败')); return }
      resolve(data.slice(start + 7))
    }
    reader.onerror = () => reject(new Error('文件读取失败'))
    reader.onabort = () => reject(new DOMException('文件读取已取消', 'AbortError'))
    reader.readAsDataURL(file)
  })
}
