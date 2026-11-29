#!/usr/bin/env node
// 页面跳转预检：抓「`showPage()` 收到一个不存在的页面键」。
//
// ── 为什么需要这道闸 ────────────────────────────────────────
// `app.js::showPage` 的最后一步是：
//
//     const page = PAGES.includes(target) ? target : 'overview'
//
// 也就是说**未知键不会报错，静默回落到 `overview`（报表页）**。
// 2026-11-29 用户点「去 WebDAV 同步页」跳到报表，根因就是前端那张映射表里
// 存的是显示名 `'WebDAV 同步'` 而不是页面键 `'webdav-sync'`。
//
// 这类错的形状很坏：
//   · 编译通过（就是个字符串）；
//   · 页面能画（按钮在那儿）；
//   · 点下去也不报错（`showPage` 接受了它）；
//   · 只是去了别的页 —— 用户只能靠「怎么跳这儿来了」发现。
//
// ── 判据 ────────────────────────────────────────────────────
//   1. 从 `ui/app.js` 读出真实的 `PAGES` 数组；
//   2. 扫前端源码里所有 `showPage('...')` / `showPage("...")` 字面量；
//   3. 再扫 `OWNER_PAGES` 这类「映射表」里的 key 字段；
//   4. 任何不在 `PAGES` 里的键 → 报错。
//
// 只认字符串字面量。变量、模板串一律跳过（宁可漏报，不要误报）。
import { readFileSync, readdirSync, existsSync } from 'node:fs'
import path from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const APP_JS = path.join(ROOT, 'desktop-tauri/ui/app.js')
const SRC_DIRS = [
  path.join(ROOT, 'desktop-tauri/ui-islands/src'),
  path.join(ROOT, 'desktop-tauri/mobile/src'),
]

let appSrc
try {
  appSrc = readFileSync(APP_JS, 'utf8')
} catch (error) {
  console.error(`precheck:pages 读不到 ${APP_JS}（${error.message}）`)
  process.exit(1)
}

// `const PAGES = ['a', 'b', ...]`
const pagesMatch = appSrc.match(/const\s+PAGES\s*=\s*\[([\s\S]*?)\]/)
if (!pagesMatch) {
  console.error('precheck:pages 在 app.js 里找不到 `const PAGES = [...]` —— 解析规则失效了。')
  process.exit(1)
}
const PAGES = new Set(
  [...pagesMatch[1].matchAll(/['"]([^'"]+)['"]/g)].map((m) => m[1]),
)
if (PAGES.size === 0) {
  console.error('precheck:pages `PAGES` 解析出 0 个页面 —— 解析规则失效了。')
  process.exit(1)
}

function walk(dir, out) {
  let entries
  try {
    entries = readdirSync(dir, { withFileTypes: true })
  } catch {
    return
  }
  for (const entry of entries) {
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
for (const dir of SRC_DIRS) walk(dir, files)

// 扫到 0 个文件说明路径算错了 —— 那是「没检查」，不是「没问题」。
if (files.length === 0) {
  console.error('precheck:pages 扫描到 0 个文件 —— 路径不对，检查没有生效。')
  for (const dir of SRC_DIRS) {
    console.error(`  ${dir} ${existsSync(dir) ? '(存在)' : '(不存在)'}`)
  }
  process.exit(1)
}

const problems = []

for (const file of files) {
  const text = readFileSync(file, 'utf8')
  const rel = path.relative(ROOT, file).replace(/\\/g, '/')

  // ── 判据 1：showPage('xxx') 的直接调用 ──────────────────
  for (const m of text.matchAll(/showPage\??\s*\(\s*['"]([^'"]+)['"]/g)) {
    const key = m[1]
    // 插件页前缀是动态注册的，不在 PAGES 里（见 app.js 的 showPluginPage 分支）
    if (key.startsWith('plugin:')) continue
    if (!PAGES.has(key)) {
      const line = text.slice(0, m.index).split('\n').length
      problems.push({ file: rel, line, key, why: "showPage('...') 的键不在 PAGES 里" })
    }
  }

  // ── 判据 2：OWNER_PAGES 这类映射表的 key 字段 ────────────
  //
  // 匹配形如 `{ key: 'webdav-sync', label: '...' }` 的对象字面量。
  // 只在这个对象里出现 `key:` + `label:` 成对时才算 —— 避免把普通对象的
  // `key:` 属性误判成页面键。
  if (/OWNER_PAGES/.test(text)) {
    for (const m of text.matchAll(/\bkey:\s*['"]([^'"]+)['"]\s*,\s*label:/g)) {
      const key = m[1]
      if (!PAGES.has(key)) {
        const line = text.slice(0, m.index).split('\n').length
        problems.push({ file: rel, line, key, why: 'OWNER_PAGES 的 key 不在 PAGES 里（点下去会静默回落到报表页）' })
      }
    }
  }
}

if (problems.length) {
  console.error(`precheck:pages 发现 ${problems.length} 处「跳转目标不是真实页面键」：`)
  for (const p of problems) {
    console.error(`  ${p.file}:${p.line}  '${p.key}'  ${p.why}`)
  }
  console.error('')
  console.error('  `app.js::showPage` 对未知键**不报错**，会静默跳到 overview（报表页）。')
  console.error(`  合法页面键：${[...PAGES].join(' / ')}`)
  console.error('  显示名与页面键必须分开存（见 OWNER_PAGES 的注释）。')
  process.exit(1)
}

console.log(
  `precheck:pages OK — ${files.length} 个文件，${PAGES.size} 个合法页面键，没有跳到不存在的页。`,
)
