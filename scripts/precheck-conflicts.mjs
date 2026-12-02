#!/usr/bin/env node
// 合并冲突标记预检：抓「源码里残留 `<<<<<<<` / `=======` / `>>>>>>>`」。
//
// ── 为什么需要这道闸 ────────────────────────────────────────
// 2026-12-02 合并上游 v3.6.2 时，`desktop-tauri/ui/sidebar-layout.js` 里
// 残留了一段冲突块（第 280 行的 `>>>>>>> c3ed088f…`）。后果：
//
//   · JS 整个文件**解析失败** → `window.wbSidebarLayout` 未定义
//   · `sidebar-pane.tsx` 取不到布局 → **侧边栏一项菜单都不渲染**
//   · 但 index.html 的标题、底部「本机 / 主题」是静态 HTML → 照常显示
//
// 于是用户看到的是「软件能开、侧边栏全空」，而**所有 CI 都是绿的**：
//   · `tsc` 不管 `.js`（这个文件是经典脚本，不进构建）
//   · `frontend-artifacts` 只校验 `ui/islands/*` 这几个构建产物能否复现
//     —— `sidebar-layout.js` 不是产物，属于直接加载的源文件
//   · 那轮合并后的「冲突清零」扫描只写了 `--include=*.rs --include=*.ts …`
//     **漏了 `.js`**
//
// 判据只有一条：任何文本文件里出现行首的冲突标记 → 报错。
// 不按扩展名白名单扫（那正是上一次出错的形状），改成**扩展名黑名单**：
// 只跳过二进制与体积异常的文件。
import { readFileSync, readdirSync, statSync } from 'node:fs'
import path from 'node:path'
import process from 'node:process'

const ROOT = path.resolve(import.meta.dirname, '..')

// 二进制 / 生成物的扩展名：读成文本没有意义，且可能很大。
const SKIP_EXT = new Set([
  '.png', '.jpg', '.jpeg', '.gif', '.webp', '.ico', '.bmp', '.tiff', '.avif',
  '.woff', '.woff2', '.ttf', '.otf', '.eot',
  '.zip', '.gz', '.tgz', '.br', '.7z', '.rar', '.xz', '.zst',
  '.pdf', '.mp3', '.mp4', '.mov', '.webm', '.wav', '.ogg',
  '.wasm', '.node', '.exe', '.dll', '.so', '.dylib', '.bin', '.jks', '.keystore',
  '.db', '.db-wal', '.db-shm', '.sqlite', '.lock',
])
// 目录：依赖与构建产物不参与（它们本来就可能是别人写坏的文本）。
const SKIP_DIR = new Set([
  'node_modules', 'target', '.git', 'dist', '.workbuddy', '.svelte-kit',
  'gen', '__pycache__', '.venv', 'venv',
])
// 单文件上限：超过就不读（正常源码不会有 4 MB 的单文件）。
const MAX_BYTES = 4 * 1024 * 1024

// 行首冲突标记。`=======` 单独出现时要求整行只有等号，避免误伤 Markdown 分隔线
// （`---`）与代码里的 `======` 注释行 —— 仍然可能误报，但那属于极少数，
// 报出来让人看一眼比漏掉好。
const MARKERS = [
  { re: /^<{7}(?:[ \t].*)?$/m, what: '<<<<<<<（冲突起始）' },
  { re: /^>{7}(?:[ \t].*)?$/m, what: '>>>>>>>（冲突结束）' },
  { re: /^={7}$/m, what: '=======（冲突分隔）' },
]

const files = []
function walk(dir) {
  let entries
  try {
    entries = readdirSync(dir, { withFileTypes: true })
  } catch {
    return
  }
  for (const entry of entries) {
    if (entry.isSymbolicLink()) continue
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      if (SKIP_DIR.has(entry.name)) continue
      walk(full)
      continue
    }
    if (!entry.isFile()) continue
    const ext = path.extname(entry.name).toLowerCase()
    if (SKIP_EXT.has(ext)) continue
    // `.db-wal` 这类复合后缀：extname 只给 `.db-wal` 的前提是名字里只有最后一个点，
    // 所以上面已按需覆盖；这里再兜一层。
    if (/\.(db|sqlite)(-wal|-shm)?$/.test(entry.name)) continue
    let size = 0
    try {
      size = statSync(full).size
    } catch {
      continue
    }
    if (size > MAX_BYTES) continue
    files.push(full)
  }
}
walk(ROOT)

const problems = []
for (const file of files) {
  let text
  try {
    text = readFileSync(file, 'utf8')
  } catch {
    continue
  }
  // 快速排除：绝大多数文件连一个 `<` 开头都没有。
  if (!text.includes('<<<<<<<') && !text.includes('>>>>>>>') && !text.includes('=======')) continue
  for (const marker of MARKERS) {
    const hit = marker.re.exec(text)
    if (!hit) continue
    const line = text.slice(0, hit.index).split('\n').length
    problems.push({ file: path.relative(ROOT, file), line, what: marker.what })
    break // 一个文件报一次就够，避免同一处刷屏
  }
}

if (problems.length) {
  console.error(`precheck:conflicts 发现 ${problems.length} 个文件残留合并冲突标记：`)
  for (const p of problems) {
    console.error(`  ${p.file}:${p.line}  ${p.what}`)
  }
  console.error('')
  console.error('  冲突标记会让整个文件**解析失败**，而这类错常常是静默的：')
  console.error('  `.js` 不进 tsc、也不是构建产物，CI 全绿但运行时整块不渲染。')
  console.error('  确认该块应保留哪一侧后删掉标记（两侧都要时手工合并）。')
  process.exit(1)
}

console.log(`precheck:conflicts OK — 扫了 ${files.length} 个文本文件，没有残留冲突标记。`)
