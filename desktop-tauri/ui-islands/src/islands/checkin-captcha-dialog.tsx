import * as React from 'react'
import { Button, Dialog, DialogBody, DialogContent, DialogFooter, DialogHeader, DialogTitle, Spinner } from '@ui'
import { bridgeApi, errorMessage, loadCenter } from './checkin-store'
import { openExternal } from './update-shared'
import { t } from '../i18n'

/**
 * 领取验证弹窗：把上游要求的「人机验证」搬进签到中心。
 *
 * ── 这是什么，不是什么 ──────────────────────────────────────
 * 这里**不识别验证码、不模拟滑动轨迹、不做任何绕过**。它只是把阿里云官方
 * 验证组件加载起来，让用户自己滑那一下 —— 行为风控对抗的正是「机器假装
 * 人手滑」，绕它等于拿账号冒险。用户明确要求过：只手动签到，要考虑风控。
 *
 * ── 为什么不是「打开官网让用户去签」 ────────────────────────
 * 小浣熊 2026-12-10 起把每日积分改成「主动领取 + 阿里云滑块」，
 * 官方前端 `initAliyunCaptcha` 的参数里**没有任何 origin / 域名限制**
 * （只有 `SceneId` / `prefix` / `region` 三个公开常量，见
 * `raccoon/balance.rs` 模块头的抓包记录），所以这套组件在非官方页面
 * 也能正常初始化。把它嵌进签到中心，用户就不用为了滑一下跳出去。
 *
 * ── 三步链路（与官方顺序一致）─────────────────────────────
 *   poll     → 插件调 `daily-claim/prepare` 拿 `claim_token`，连同
 *              `sceneId` / `prefix` / `region` 一起下发（`claim.verification.poll`）
 *   滑块     → 本组件加载 SDK、用户手动滑完，拿到 `captchaVerifyParam`
 *   complete → 带着 `claimToken` + `captchaParam` 回插件兑奖
 *              （`claim.verification.complete` → `POST points/v2/daily-claim`）
 *
 * 令牌由本组件暂存在内存里、随 complete 原样带回：插件侧不落盘，
 * 也就不存在「令牌早过期了界面还以为有效」的状态残留。
 */

const SDK_SRC = 'https://o.alicdn.com/captcha-frontend/aliyunCaptcha/AliyunCaptcha.js'
const SDK_TIMEOUT_MS = 15_000
/** 兜底：阿里云组件初始化失败时，给用户一条明确的出路（官方页面自己签）。 */
const FALLBACK_URL = 'https://xiaohuanxiong.com/work/home'

/** 插件 `claim.verification.poll` 返回的任务描述 */
type CaptchaTask = {
  kind?: string
  sceneId?: string
  prefix?: string
  region?: string
  claimToken?: string
  points?: number
  accountId?: string
  provider?: string
}

export type CaptchaRequest = {
  accountId: string
  provider: string
  /** 账号显示名，只用于标题 */
  name?: string
}

type InitCaptchaOptions = {
  SceneId: string
  mode?: string
  element?: string
  button?: string
  language?: string
  slideStyle?: { width: number; height: number }
  rem?: number
  getInstance?: (instance: unknown) => void
  captchaVerifyCallback?: (param: string) => Promise<{ captchaResult: boolean; bizResult: boolean }>
  onBizResultCallback?: (success: boolean) => void
  onError?: (error: unknown) => void
  onClose?: (reason: unknown) => void
}

type CaptchaWindow = Window & {
  AliyunCaptchaConfig?: { region?: string; prefix?: string }
  initAliyunCaptcha?: (options: InitCaptchaOptions) => Promise<unknown> | void
}

/**
 * 只加载一次 SDK。失败时把 promise 清空，下次点击可以重试 ——
 * 网络抖动不该让整个签到页永久失去这个能力。
 */
let sdkPromise: Promise<void> | null = null

function loadSdk(): Promise<void> {
  const scope = window as CaptchaWindow
  if (typeof scope.initAliyunCaptcha === 'function') return Promise.resolve()
  if (sdkPromise) return sdkPromise
  sdkPromise = new Promise<void>((resolve, reject) => {
    const existing = document.querySelector<HTMLScriptElement>(`script[src="${SDK_SRC}"]`)
    const script = existing ?? document.createElement('script')
    const timer = window.setTimeout(() => {
      cleanup()
      sdkPromise = null
      reject(new Error('验证组件加载超时，请检查网络后重试'))
    }, SDK_TIMEOUT_MS)
    const cleanup = () => {
      window.clearTimeout(timer)
      script.removeEventListener('load', onLoad)
      script.removeEventListener('error', onError)
    }
    const onLoad = () => {
      cleanup()
      if (typeof (window as CaptchaWindow).initAliyunCaptcha === 'function') {
        resolve()
        return
      }
      script.remove()
      sdkPromise = null
      reject(new Error('验证组件已下载但未初始化，请稍后重试'))
    }
    const onError = () => {
      cleanup()
      script.remove()
      sdkPromise = null
      reject(new Error('验证组件加载失败，请检查网络后重试'))
    }
    script.addEventListener('load', onLoad)
    script.addEventListener('error', onError)
    if (!existing) {
      script.src = SDK_SRC
      script.async = true
      document.head.appendChild(script)
    }
  })
  return sdkPromise
}

/** 上游错误码 → 是否需要重新滑一次（对齐官网前端 `7052-*.js` 的判据） */
function shouldReslide(message: string): boolean {
  // 1000206 = 领取失败（可重试）；1000201/1000202 = 验证串无效或不可用
  // 官网的判据是「只有 1000206 保留验证结果」，其余一律要求重滑。
  return !message.includes('1000206')
}

type Phase = 'preparing' | 'ready' | 'verifying' | 'submitting' | 'done' | 'error'

export function CheckinCaptchaDialog({ request, onClose }: {
  request: CaptchaRequest | null
  onClose: () => void
}): React.ReactElement | null {
  const [phase, setPhase] = React.useState<Phase>('preparing')
  const [task, setTask] = React.useState<CaptchaTask | null>(null)
  const [message, setMessage] = React.useState('')

  // SDK 的 element / button 需要稳定的 DOM id；用 ref 生成一次，避免重渲染换 id
  const ids = React.useRef({ element: '', button: '' })
  if (!ids.current.element) {
    const seed = Math.random().toString(36).slice(2, 10)
    ids.current = { element: `ck-captcha-${seed}`, button: `ck-captcha-btn-${seed}` }
  }

  // 每次打开都重置状态（同一个弹窗复用，不在关闭后残留上一次的结果）
  React.useEffect(() => {
    if (!request) return
    setPhase('preparing')
    setTask(null)
    setMessage('')
  }, [request])

  // ① poll：向插件要一次领取登记
  React.useEffect(() => {
    if (!request) return
    let alive = true
    void (async () => {
      try {
        const result = await bridgeApi().zcodeClaimVerification?.({
          action: 'poll',
          provider: request.provider,
          accountId: request.accountId,
        })
        if (!alive) return
        const payload = (result ?? {}) as { task?: CaptchaTask | null; alreadyClaimed?: boolean; message?: string }
        if (payload.alreadyClaimed) {
          setPhase('done')
          setMessage(payload.message || t('今日积分已入账，无需再验证'))
          void loadCenter(true)
          return
        }
        const next = payload.task ?? null
        if (!next?.claimToken) {
          // 插件答「没有任务」= 这家还没接入这条通道，或今天确实不用验证
          setPhase('error')
          setMessage(t('该账号当前不需要验证，或暂不支持在此验证'))
          return
        }
        setTask(next)
        setPhase('ready')
      } catch (error) {
        if (!alive) return
        setPhase('error')
        setMessage(errorMessage(error))
      }
    })()
    return () => { alive = false }
  }, [request])

  // ② 加载 SDK 并初始化（等 task 到手才做，因为 SceneId 由插件下发）
  //
  // 依赖用 `initKey` 而不是 `phase`：phase 在「ready → submitting → ready」
  // 之间来回变，若把它放进依赖，每次提交都会先销毁再重建验证组件，
  // 用户会看到滑块闪一下重新加载。key 里带 claimToken，令牌换了才重建。
  const initKey = request && task?.claimToken ? `${request.accountId}:${task.claimToken}` : ''
  React.useEffect(() => {
    if (!initKey || !request || !task) return
    let alive = true
    let instance: unknown = null
    void (async () => {
      try {
        await loadSdk()
        if (!alive) return
        const scope = window as CaptchaWindow
        // 区域与前缀由插件下发（官网 JS 里是公开常量）；缺失时回落官网实测值
        scope.AliyunCaptchaConfig = {
          region: task.region || 'cn',
          prefix: task.prefix || 'hk1r5l',
        }
        const init = scope.initAliyunCaptcha
        if (typeof init !== 'function') throw new Error('验证组件未就绪，请稍后重试')
        await Promise.resolve(init({
          SceneId: task.sceneId || '1pkmy0x3',
          mode: 'popup',
          element: `#${ids.current.element}`,
          button: `#${ids.current.button}`,
          language: 'cn',
          slideStyle: { width: 320, height: 40 },
          rem: Math.min(1, (window.innerWidth - 32) / 320),
          getInstance: (value: unknown) => { instance = value },
          // ③ 用户滑完：把 SDK 给的验证串原样交给插件兑奖
          captchaVerifyCallback: async (captchaVerifyParam: string) => {
            if (!alive) return { captchaResult: false, bizResult: false }
            setPhase('submitting')
            setMessage('')
            try {
              const result = await bridgeApi().zcodeClaimVerification?.({
                action: 'complete',
                provider: task.provider || request.provider,
                accountId: task.accountId || request.accountId,
                claimToken: task.claimToken,
                // SDK 给的就是 JSON 字符串，原样透传（上游要的正是字符串）
                captchaParam: captchaVerifyParam,
              }) as { result?: { success?: boolean; msg?: string; credit?: string }; message?: string } | null
              const claim = result?.result ?? {}
              if (claim.success) {
                setPhase('done')
                setMessage(claim.msg || t('已领取'))
                void loadCenter(true)
                return { captchaResult: true, bizResult: true }
              }
              // 业务失败：文案给用户看，是否重滑由错误码决定
              const text = claim.msg || result?.message || t('领取未完成')
              setPhase('ready')
              setMessage(text)
              return { captchaResult: shouldReslide(text), bizResult: false }
            } catch (error) {
              const text = errorMessage(error)
              setPhase('ready')
              setMessage(text)
              return { captchaResult: shouldReslide(text), bizResult: false }
            }
          },
          onBizResultCallback: (success: boolean) => {
            if (!alive) return
            if (success) {
              setPhase('done')
              void loadCenter(true)
            }
          },
          onError: (error: unknown) => {
            if (!alive) return
            setPhase('error')
            setMessage(typeof error === 'string' ? error : t('验证组件出错，请重试'))
          },
          onClose: () => { /* 用户关掉滑块不算失败，允许再点 */ },
        }))
        if (!alive) return
        // 自动唤起一次滑块，省掉「再点一下按钮」这一步
        window.setTimeout(() => {
          if (!alive) return
          document.getElementById(ids.current.button)?.click()
        }, 120)
      } catch (error) {
        if (!alive) return
        setPhase('error')
        setMessage(errorMessage(error))
      }
    })()
    return () => {
      alive = false
      // 卸载时销毁实例，避免下次打开叠出第二个滑块
      const destroy = (instance as { destroy?: () => void } | null)?.destroy
      if (typeof destroy === 'function') {
        try { destroy.call(instance) } catch { /* 组件自己已经清过，忽略 */ }
      }
    }
  }, [initKey])

  if (!request) return null

  const busy = phase === 'preparing' || phase === 'verifying' || phase === 'submitting'
  const title = request.name
    ? t('{name} · 领取验证', { name: request.name })
    : t('领取验证')

  return <Dialog open onOpenChange={open => { if (!open) onClose() }}>
    <DialogContent className='w-[min(420px,calc(100vw-40px))]'>
      <DialogHeader>
        <DialogTitle>{title}</DialogTitle>
      </DialogHeader>
      <DialogBody className='space-y-3'>
        {phase === 'preparing'
          ? <div className='flex items-center gap-2 text-[12.5px] text-muted-foreground'>
              <Spinner className='size-4 shrink-0' />{t('正在向上游登记本次领取…')}
            </div>
          : null}
        {task?.points
          ? <p className='text-[12.5px] text-muted-foreground'>{t('本次可领取 {points} 积分', { points: String(task.points) })}</p>
          : null}
        {phase === 'ready' || phase === 'submitting'
          ? <p className='text-[12.5px] text-muted-foreground'>{t('请手动完成滑块验证，验证由上游服务端核验')}</p>
          : null}
        {/* SDK 挂载点：滑块弹层由阿里云组件自己渲染在这里 */}
        <div id={ids.current.element} className='flex min-h-[44px] items-center justify-center' />
        <button id={ids.current.button} type='button' className='hidden' aria-hidden='true' tabIndex={-1} />
        {message
          ? <p className={`break-words text-[12.5px] ${phase === 'error' ? 'text-destructive' : 'text-muted-foreground'}`}>{message}</p>
          : null}
        {phase === 'submitting'
          ? <div className='flex items-center gap-2 text-[12.5px] text-muted-foreground'>
              <Spinner className='size-4 shrink-0' />{t('正在提交验证结果…')}
            </div>
          : null}
      </DialogBody>
      <DialogFooter>
        {phase === 'ready'
          ? <Button size='sm' variant='ghost' type='button' onClick={() => {
              document.getElementById(ids.current.button)?.click()
            }}>{t('重新验证')}</Button>
          : null}
        {/* 组件加载不出来时给一条明确的出路：官方页面自己签，结果一样进账 */}
        {phase === 'error'
          ? <Button size='sm' variant='ghost' type='button' onClick={() => { void openExternal(FALLBACK_URL) }}>
              {t('去官网领取')}
            </Button>
          : null}
        <Button size='sm' variant='outline' type='button' disabled={busy} onClick={onClose}>
          {phase === 'done' ? t('完成') : t('取消')}
        </Button>
      </DialogFooter>
    </DialogContent>
  </Dialog>
}

/** 供签到结果调起的入口：插件报 `captcha` 时由 store 直接打开，无需用户点按钮。 */
export function useCaptchaDialog(): {
  request: CaptchaRequest | null
  open: (request: CaptchaRequest) => void
  close: () => void
} {
  const [request, setRequest] = React.useState<CaptchaRequest | null>(null)
  return {
    request,
    open: (next: CaptchaRequest) => setRequest(next),
    close: () => {
      setRequest(null)
      // 关掉弹窗后刷新一次，让「需人工处理」按最新账单变成「已签」
      void loadCenter(true)
    },
  }
}

