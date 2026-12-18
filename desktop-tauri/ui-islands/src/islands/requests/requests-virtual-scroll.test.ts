import { afterEach, describe, expect, it } from 'vitest'
import { Virtualizer, elementScroll, type VirtualizerOptions } from '@tanstack/react-virtual'
import { requestsPageActive } from './requests-page-state'

/**
 * 回归：请求日志页切页回来后不跟随最新记录。
 *
 * 根因在 TanStack Virtual 的「尺寸变化滚动补偿」：
 * 切页时 `.page` 变成 display:none，已挂载行被 ResizeObserver 量成 0 高写进缓存；
 * 切回来重新量回 48 时，`resizeItem` 判定 `itemStart + itemSize <= scrollOffset`
 * （0 + 0 <= 0）成立，把每行 +48 当成「锚点上方变化」补偿进 scrollTop，
 * 24 行累积 1152px，列表就停在旧位置（range.startIndex 变成 24）。
 *
 * 修法：页面隐藏期间停用虚拟化（`enabled: virtual && pageActive`），
 * 缓存随之清空、观察器断开，重新激活时从顶部重新测量。
 */

type FakeScroller = {
  scrollTop: number
  clientHeight: number
  scrollHeight: number
  addEventListener(): void
  removeEventListener(): void
  scrollTo(options: { top?: number }): void
}

function createHarness() {
  const scroller: FakeScroller = {
    scrollTop: 0,
    clientHeight: 700,
    scrollHeight: 4800,
    addEventListener() {},
    removeEventListener() {},
    scrollTo(options) {
      if (options && typeof options.top === 'number') this.scrollTop = options.top
    },
  }
  const options = (enabled: boolean, count = 100): VirtualizerOptions<HTMLDivElement, HTMLDivElement> => ({
    count,
    getScrollElement: () => scroller as unknown as HTMLDivElement,
    estimateSize: () => 48,
    overscan: 8,
    scrollPaddingStart: 34,
    enabled,
    scrollToFn: elementScroll,
    observeElementRect: (_instance, cb) => {
      cb({ width: 800, height: 700 })
      return () => {}
    },
    observeElementOffset: () => () => {},
  })
  return { scroller, options }
}

const VISIBLE_ROWS = 24

type VirtualInternals = { getMeasurements(): unknown }

function refreshMeasurements(v: Virtualizer<HTMLDivElement, HTMLDivElement>): void {
  (v as unknown as VirtualInternals).getMeasurements()
}

function measureRows(v: Virtualizer<HTMLDivElement, HTMLDivElement>, height: number): void {
  for (let i = 0; i < VISIBLE_ROWS; i += 1) v.resizeItem(i, height)
  refreshMeasurements(v)
}

describe('requests 虚拟列表切页恢复', () => {
  afterEach(() => {
    delete (window as { wbApp?: unknown }).wbApp
  })

  it('requestsPageActive：当前页是 requests 或外壳未提供 currentPage 时视为激活', () => {
    const host = window as { wbApp?: { currentPage?: string } }
    host.wbApp = { currentPage: 'requests' }
    expect(requestsPageActive()).toBe(true)
    host.wbApp = { currentPage: 'overview' }
    expect(requestsPageActive()).toBe(false)
    host.wbApp = {}
    expect(requestsPageActive()).toBe(true)
  })

  it('隐藏期间停用虚拟化后切回：scrollTop 保持 0，range 从第 0 行开始', () => {
    const { scroller, options } = createHarness()
    let active = true
    const count = 100
    const v = new Virtualizer(options(count > 30 && active))
    v._willUpdate()
    refreshMeasurements(v)
    measureRows(v, 48)
    expect(scroller.scrollTop).toBe(0)

    // 切走：.page 变 display:none，React 重渲染把 enabled 置为 false
    active = false
    v.setOptions(options(count > 30 && active))
    v.getVirtualItems()
    v._willUpdate()
    // 隐藏期间 ResizeObserver 报 0 高（此时虚拟化已停用，应被忽略）
    measureRows(v, 0)

    // 切回：恢复显示，enabled 回到 true，行重新量回 48
    active = true
    v.setOptions(options(count > 30 && active))
    v.getVirtualItems()
    v._willUpdate()
    measureRows(v, 48)

    expect(scroller.scrollTop).toBe(0)
    expect(v.calculateRange()?.startIndex).toBe(0)
  })

  it('根因复现：不停用虚拟化时 0 高再量回 48 会把 scrollTop 累积推走整屏行高', () => {
    const { scroller, options } = createHarness()
    const v = new Virtualizer(options(true))
    v._willUpdate()
    refreshMeasurements(v)
    measureRows(v, 48)
    expect(scroller.scrollTop).toBe(0)

    // 隐藏：行高被量成 0
    measureRows(v, 0)
    expect(scroller.scrollTop).toBe(0)

    // 显示：重新量回 48，每行 +48 被补偿进 scrollTop
    measureRows(v, 48)
    expect(scroller.scrollTop).toBe(VISIBLE_ROWS * 48)
    expect(v.calculateRange()?.startIndex).toBe(VISIBLE_ROWS)
  })
})
