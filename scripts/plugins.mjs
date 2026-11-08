/**
 * 插件构建 / 同步 / 校验 —— 全仓唯一实现。
 *
 * 事实源：从 `cargo metadata` 推导 workspace 成员中「带 cdylib lib target、
 * 且没有 bin target」的 crate。bin target 用来排除宿主自身（mateinfinity 同时产出
 * cdylib 和 bin），因此这里没有任何硬编码的插件名字；插件目录将来挪到
 * plugins/，只要 workspace members 与 .gitmodules 更新，本脚本无需改动。
 *
 * 本脚本负责三件事（其它地方只消费结果，不维护第二份白名单）：
 *   1) 构建全部插件（cargo build -p <推导出的 crate>）
 *   2) 把 DLL 从 <target_directory>/<profile>/ 复制到 src-tauri/resources/
 *   3) 写清单 resources/plugins.json（crate / 版本 / 文件名 / 大小 / sha256 / 构建时间 / profile），
 *      并在写完之后做断言校验：清单内每个 DLL 存在、无清单之外的 DLL、profile 与本次构建一致、
 *      大小与 sha256 匹配。任一不满足直接失败退出（exit 1），不静默。
 *
 * 用法：
 *   node scripts/plugins.mjs list                      # 打印推导出的插件清单
 *   node scripts/plugins.mjs build <debug|release>     # 构建 + 同步 + 校验
 *   node scripts/plugins.mjs sync  <debug|release>     # 仅同步 + 校验（DLL 已构建过）
 *   node scripts/plugins.mjs verify <debug|release>    # 只校验（不复制），用于打包后/CI 断言
 */
import { execSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = resolve(fileURLToPath(new URL('.', import.meta.url)), '..')
const RESOURCES_DIR = join(ROOT, 'src-tauri', 'resources')
const MANIFEST_NAME = 'plugins.json'
const PROFILES = ['debug', 'release']
/** 构建产物扩展名白名单：只按扩展名识别 DLL，不按命名约定过滤（清单即权威）。 */
const ARTIFACT_EXT_RE = /\.(dll|so|dylib)$/i

function fail(message) {
  console.error(`\n[plugins] 错误：${message}\n`)
  process.exit(1)
}

/** 运行 cargo，返回 stdout。Windows 上 cargo 是 .cmd，必须走 shell。 */
function cargo(args) {
  // 参数只含 crate 名 / 固定 flag，不含空格与 shell 元字符，直接拼接即可
  return execSync(['cargo', ...args].join(' '), { cwd: ROOT, encoding: 'utf8' }).trim()
}

/** 从 cargo metadata 推导插件集合 + workspace target 目录（不依赖任何目录约定）。 */
function derivePlugins() {
  const metadata = JSON.parse(cargo(['metadata', '--no-deps', '--format-version', '1']))
  const members = new Set(metadata.workspace_members)
  const plugins = []
  for (const pkg of metadata.packages) {
    if (!members.has(pkg.id)) continue
    // 宿主自身（mateinfinity）同时产出 bin，插件 crate 只有 lib —— 据此排除，无需硬编码包名。
    if (pkg.targets.some((t) => t.kind.includes('bin'))) continue
    const lib = pkg.targets.find((t) => t.crate_types.includes('cdylib'))
    if (!lib) continue
    plugins.push({ crateName: pkg.name, libName: lib.name, version: pkg.version })
  }
  plugins.sort((a, b) => a.crateName.localeCompare(b.crateName))
  return { plugins, targetDir: metadata.target_directory }
}

/** cdylib 的产物文件名（Windows 无 lib 前缀；Linux/macOS 有）。 */
function artifactName(libName) {
  if (process.platform === 'win32') return `${libName}.dll`
  if (process.platform === 'darwin') return `lib${libName}.dylib`
  return `lib${libName}.so`
}

function sha256(path) {
  return createHash('sha256').update(readFileSync(path)).digest('hex')
}

/** 按清单复制 DLL，返回清单条目（大小/sha256 取自源产物）。 */
function copyArtifacts(profile, plugins, targetDir) {
  const srcDir = join(targetDir, profile)
  mkdirSync(RESOURCES_DIR, { recursive: true })

  const missing = []
  const entries = []
  for (const plugin of plugins) {
    const file = artifactName(plugin.libName)
    const src = join(srcDir, file)
    if (!existsSync(src)) {
      missing.push(src)
      continue
    }
    const stat = statSync(src)
    entries.push({
      crate: plugin.crateName,
      file,
      version: plugin.version,
      size: stat.size,
      sha256: sha256(src),
      built_at: stat.mtime.toISOString(),
    })
  }
  if (missing.length > 0) {
    fail(
      `以下插件产物不存在：\n  ${missing.join('\n  ')}\n` +
        `插件 crate 已由 workspace members 声明，但 ${profile} 产物缺失。请在仓库根目录执行 ` +
        `node scripts/plugins.mjs build ${profile}（不要只在插件自己的目录里 cargo build）。`,
    )
  }

  for (const entry of entries) {
    copyFileSync(join(srcDir, entry.file), join(RESOURCES_DIR, entry.file))
  }
  return entries
}

/**
 * 校验 resources/ 与清单的一致性。任何一条不满足都抛错（由调用方 fail）。
 * profile 断言的意义：清单记录了本次构建 profile，防止 debug DLL 混进 release 包。
 */
function verify(entries, profile, plugins) {
  const problems = []
  const expected = new Set(entries.map((e) => e.file))
  const present = readdirSync(RESOURCES_DIR).filter((name) => ARTIFACT_EXT_RE.test(name))

  if (entries.length !== plugins.length || plugins.some((p) => !expected.has(artifactName(p.libName)))) {
    const missing = plugins.map((p) => artifactName(p.libName)).filter((file) => !expected.has(file))
    problems.push(`清单与 cargo metadata 不一致，缺少 crate 条目：${missing.join(', ') || '（数量不符）'}`)
  }
  for (const file of expected) {
    if (!present.includes(file)) problems.push(`缺少插件 DLL：${file}`)
  }
  for (const file of present) {
    if (!expected.has(file)) {
      problems.push(`resources/ 中存在清单之外的 DLL：${file}（历史残留或已移除的插件，请删除该文件后重试）`)
    }
  }
  for (const entry of entries) {
    const dst = join(RESOURCES_DIR, entry.file)
    if (!existsSync(dst)) continue // 上面已记录「缺少」
    const stat = statSync(dst)
    if (stat.size !== entry.size) {
      problems.push(`${entry.file} 大小不一致：清单 ${entry.size} 字节，实际 ${stat.size} 字节`)
    } else if (sha256(dst) !== entry.sha256) {
      problems.push(`${entry.file} sha256 不一致（复制损坏，或源 DLL 在同步期间被替换）`)
    }
  }
  if (problems.length > 0) {
    fail(`插件产物校验失败（profile=${profile}）：\n  ${problems.join('\n  ')}`)
  }
}

function writeManifest(entries, profile) {
  const manifest = {
    schema: 1,
    generated_at: new Date().toISOString(),
    profile,
    plugins: entries,
  }
  const path = join(RESOURCES_DIR, MANIFEST_NAME)
  writeFileSync(path, `${JSON.stringify(manifest, null, 2)}\n`, 'utf8')

  // 写回读：确保运行时解析到的 profile 与本次构建一致（防止清单被旧内容覆盖）。
  const written = JSON.parse(readFileSync(path, 'utf8'))
  if (written.profile !== profile) {
    fail(`清单写入后 profile 不一致：期望 ${profile}，实际 ${written.profile}`)
  }
  return manifest
}

function sync(profile) {
  const { plugins, targetDir } = derivePlugins()
  if (plugins.length === 0) fail('cargo metadata 里没有推导出任何插件 crate，请检查 workspace members 与 crate-type')
  console.log(`[plugins] profile=${profile}，共 ${plugins.length} 个插件：${plugins.map((p) => p.crateName).join(', ')}`)

  const entries = copyArtifacts(profile, plugins, targetDir)
  verify(entries, profile, plugins)
  const manifest = writeManifest(entries, profile)
  console.log(`[plugins] 已同步 ${entries.length} 个 DLL 并写入 resources/${MANIFEST_NAME}（profile=${manifest.profile}）`)
  for (const entry of entries) {
    console.log(`[plugins]   ${entry.file}  ${entry.version}  ${entry.size} B  sha256=${entry.sha256.slice(0, 12)}…`)
  }
}

/** 只校验，不复制：用于打包后/CI 断言 resources 与清单、与 cargo metadata 三者一致。 */
function verifyOnly(profile) {
  const { plugins } = derivePlugins()
  const manifestPath = join(RESOURCES_DIR, MANIFEST_NAME)
  if (!existsSync(manifestPath)) fail(`未找到插件清单 ${manifestPath}，请先执行 node scripts/plugins.mjs build ${profile}`)
  const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'))
  if (manifest.profile !== profile) fail(`插件清单 profile=${manifest.profile} 与期望的 ${profile} 不一致，可能混入了其它 profile 的 DLL`)
  const entries = Array.isArray(manifest.plugins) ? manifest.plugins : []
  verify(entries, profile, plugins)
  console.log(`[plugins] 校验通过：${entries.length} 个插件，profile=${profile}，与 cargo metadata 一致`)
}

function build(profile) {
  const { plugins } = derivePlugins()
  if (plugins.length === 0) fail('cargo metadata 里没有推导出任何插件 crate，请检查 workspace members 与 crate-type')
  const args = ['build', ...(profile === 'release' ? ['--release'] : []), ...plugins.flatMap((p) => ['-p', p.crateName])]
  console.log(`[plugins] cargo ${args.join(' ')}`)
  cargo(args)
  sync(profile)
}

const [command, profile] = process.argv.slice(2)
if (command === 'list') {
  const { plugins, targetDir } = derivePlugins()
  console.log(JSON.stringify({ targetDir, plugins: plugins.map((p) => ({ crate: p.crateName, file: artifactName(p.libName), version: p.version })) }, null, 2))
} else if (command === 'sync' || command === 'build' || command === 'verify') {
  if (!PROFILES.includes(profile)) fail(`Usage: node scripts/plugins.mjs ${command} <${PROFILES.join('|')}>`)
  if (command === 'build') build(profile)
  else if (command === 'sync') sync(profile)
  else verifyOnly(profile)
} else {
  fail('Usage: node scripts/plugins.mjs <list | build <profile> | sync <profile> | verify <profile>>')
}
