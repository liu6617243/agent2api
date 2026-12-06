/**
 * MCP 网关 · 极小的共享层：只放 toast 桥接。
 *
 * 与技能仓库 / WebDAV 同步页约定一致：弹提示走桌面壳的 `window.wbApp.toast`，
 * 不自己造一套浮层。单独一份而不是从 `skills-hub-shared` 引，是为了不给这一页
 * 带上技能仓库那堆状态（避免两页的进入信号互相串味，见 webdav-sync-shared 的注释）。
 */

type ToastApi = { wbApp?: { toast?: (message: string, kind?: 'err' | 'ok') => void } }

export function toast(message: string, kind?: 'err' | 'ok'): void {
  const host = window as unknown as ToastApi
  host.wbApp?.toast?.(message, kind)
}
