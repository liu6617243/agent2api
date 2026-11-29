/**
 * 静态检查：hook 调用是否落在「提前 return」之后。
 *
 * ── 为什么需要它 ────────────────────────────────────────────────
 * React 要求每次渲染的 hook 调用**顺序与数量完全一致**。把 `useMemo` / `useState`
 * / `useEffect` 写在 `if (loading) return …` 这种提前返回之后，首帧跳过、次帧执行，
 * React 会抛 `Rendered more hooks than during the previous render`，整个页面变成
 * 白板 —— 而 tsc 与 vite build 都是绿的（语法完全合法），只有真机才看得见。
 *
 * 2026-11-29 在 `webdav-sync-page.tsx` 上正是这么白屏的。
 *
 * ── 判据 ────────────────────────────────────────────────────────
 * 只看**组件函数体内**（顶层 `function Xxx(` 或 `const Xxx = (` / `= function`），
 * 找第一个「提前返回」所在行，之后若出现 `use[A-Z]\w*(` 或 `React.use[A-Z]\w*(`
 * 就报错。
 *
 * 「提前返回」有两种写法，都必须认（2026-11-29 第一次写这个检查时只认了前一种，
 * 注入验证时漏报，等于没检查）：
 *   · 单行条件返回：`if (loading) return <Panel/>`（最常见，就是它白屏的）
 *   · 裸返回：`return <Empty/>`（顶层缩进）
 *
 * 已知误报面：函数体内嵌套的普通函数（事件处理器）里的 return 会被当成提前返回。
 * 所以只在缩进 ≤ 2 空格时才当作提前返回；缩进更深的（事件处理器内部）忽略。
 */

import fs from 'node:fs'
import path from 'node:path'

/**
 * 仓库根：由**脚本自身位置**推出来，不用 `process.cwd()`。
 *
 * 这个脚本有两个入口，工作目录不同：
 *   · `node scripts/precheck-hooks.mjs`（从仓库根跑）
 *   · `npm --prefix desktop-tauri/ui-islands run build`（npm 把 cwd 切到那个包）
 * 用 cwd 拼相对路径，第二种入口下三个目录全都 `existsSync` 为假、扫 0 个文件，
 * 然后打印「OK — 0 个文件」—— 一个永远绿的闸门，比没有闸门更糟。
 */
const ROOT = path.resolve(import.meta.dirname, '..')

const ROOTS = [
  'desktop-tauri/ui-islands/src',
  'desktop-tauri/mobile/src',
  'desktop-tauri/ui-kit/src',
].map((dir) => path.join(ROOT, dir))

// hook 调用：允许泛型参数（`useMemo<T>(…)` / `useState<Foo>(…)`）。
//
// 泛型这一条是注入验证时才发现必须的：最初写成 `use[A-Z]\w*\s*\(`，而真实的
// 白屏那行是 `React.useMemo<m.SyncModuleRow[]>(() => {` —— `useMemo` 后面紧跟
// `<` 而不是 `(`，正则直接失配，检查器把 bug 判成 OK。等于没检查。
const HOOK = /\b(?:React\.)?use[A-Z]\w*\s*(?:<[^>()]*>\s*)?\(/

function walk(dir, out) {
  if (!fs.existsSync(dir)) return
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      if (entry.name === 'node_modules' || entry.name === 'dist') continue
      walk(full, out)
    } else if (/\.tsx?$/.test(entry.name)) {
      out.push(full)
    }
  }
}

const files = []
for (const root of ROOTS) walk(root, files)

// 扫到 0 个文件说明路径算错了 —— 那不是「没问题」，是「没检查」。直接判失败，
// 否则一个拼错的目录名会让这道闸门永久静默通过。
if (files.length === 0) {
  console.error('precheck:hooks 扫描到 0 个文件 —— 路径不对，检查没有生效。')
  for (const root of ROOTS) console.error(`  ${root} ${fs.existsSync(root) ? '(存在)' : '(不存在)'}`)
  process.exit(1)
}

const problems = []

for (const file of files) {
  const text = fs.readFileSync(file, 'utf8')
  const lines = text.split('\n')
  // 粗筛：文件里既要有 hook 又要有 return 才可能有问题
  if (!HOOK.test(text) || !/\breturn\b/.test(text)) continue

  // 找组件体：顶格（0 缩进）的 function / const X = (
  // 简化处理：逐行扫描，记录「当前是否在一个顶格声明的函数体内」
  let bodyStart = -1
  let bodyIndent = 0

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]
    const trimmed = line.trim()

    // 顶格声明开始
    if (bodyStart < 0) {
      if (
        /^(?:export\s+)?(?:default\s+)?function\s+[A-Z]\w*/.test(line) ||
        /^(?:export\s+)?(?:default\s+)?const\s+[A-Z]\w*\s*[:=]/.test(line)
      ) {
        bodyStart = i
        bodyIndent = 0
      }
      continue
    }

    // 组件体结束：回到顶格且是本文件的下一个声明 / 或遇到顶格 }
    if (trimmed === '}' && line.match(/^\}/)) {
      bodyStart = -1
      continue
    }
    if (/^(?:export\s+)?(?:default\s+)?(?:function|const|type|interface|class)\s/.test(line)) {
      bodyStart = i
      bodyIndent = 0
      continue
    }

    // 只关心「浅层」的提前返回（组件体的），缩进 ≤ 2 空格。
    // 两种写法都算：`if (cond) return …` 与裸 `return …`。
    const indent = line.length - line.trimStart().length
    if (indent > 2) continue
    const earlyReturn =
      /^\s{0,2}return\b/.test(line) ||
      /^\s{0,2}if\s*\(.*\)\s*return\b/.test(line) ||
      /^\s{0,2}if\s*\(.*\)\s*\{\s*return\b/.test(line)
    if (!earlyReturn) continue

    // 这个 return 之后，本组件体内还有 hook 吗
    for (let j = i + 1; j < lines.length; j += 1) {
      const next = lines[j]
      if (/^\}/.test(next)) break
      if (/^(?:export\s+)?(?:default\s+)?(?:function|const|type|interface|class)\s/.test(next)) break
      if (HOOK.test(next)) {
        problems.push({
          file,
          returnLine: i + 1,
          hookLine: j + 1,
          hook: next.trim().slice(0, 80),
        })
        break
      }
    }
    break // 每个组件体只看第一个提前返回
  }
}

if (problems.length) {
  console.error(`precheck:hooks 发现 ${problems.length} 处「提前 return 之后调用 hook」：`)
  for (const p of problems) {
    console.error(`  ${p.file}:${p.hookLine}  hook 在 ${p.returnLine} 行的 return 之后`)
    console.error(`    ${p.hook}`)
  }
  console.error('')
  console.error('  这类写法首帧跳过 hook、次帧执行，React 会抛')
  console.error('  `Rendered more hooks than during the previous render`，整页白屏。')
  console.error('  把 hook 提到提前返回之前，或改成普通表达式。')
  process.exit(1)
}

console.log(`precheck:hooks OK — ${files.length} 个文件，没有「提前 return 之后调用 hook」。`)
