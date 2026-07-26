/**
 * 复制插件 DLL 到 src-tauri/resources/ 目录。
 *
 * 用法：
 *   node scripts/copy-plugins.mjs debug    # 从 target/debug/ 复制
 *   node scripts/copy-plugins.mjs release  # 从 target/release/ 复制
 *
 * 跨平台（不依赖 cmd copy 或 PowerShell），tauri dev/build 都通过
 * package.json 的 predev/prebuild 钩子调用此脚本。
 */
import { copyFileSync, mkdirSync, existsSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = fileURLToPath(new URL('.', import.meta.url))
const root = resolve(__dirname, '..')

const profile = process.argv[2]
if (profile !== 'debug' && profile !== 'release') {
  console.error('Usage: node scripts/copy-plugins.mjs <debug|release>')
  process.exit(1)
}

const ext = process.platform === 'win32' ? 'dll' : 'so'
const dstDir = join(root, 'src-tauri', 'resources')
mkdirSync(dstDir, { recursive: true })

const plugins = ['nvml_plugin', 'sysinfo_plugin', 'amdgpu_plugin', 'weather_plugin', 'clipboard_plugin', 'music_player_plugin', 'mic_camera_monitor', 'smzdm_plugin', 'email_monitor_plugin']

for (const name of plugins) {
  const src = join(root, 'target', profile, `${name}.${ext}`)
  const dst = join(dstDir, `${name}.${ext}`)
  if (!existsSync(src)) {
    console.error(`[copy-plugins] 源文件不存在: ${src}，请先运行 cargo build`)
    process.exit(1)
  }
  copyFileSync(src, dst)
  console.log(`[copy-plugins] ${name}.${ext} → resources/`)
}
