import { defineConfig, presetUno, presetIcons, transformerDirectives } from 'unocss'

export default defineConfig({
  // 预设：UnoCSS 默认原子类 + 图标
  presets: [
    presetUno(),
    presetIcons({
      scale: 1.2,
      warn: true,
      // 显式声明图标集合：在 VS Code 集成终端里构建时 VSCODE_CWD 会让
      // presetIcons 跳过本地 node loader，转而走网络加载并失败。
      // 直接绑定已安装的 @iconify-json/ion，构建不再依赖运行环境。
      collections: {
        ion: () => import('@iconify-json/ion').then(m => m.icons),
      },
    }),
  ],
  transformers: [
    transformerDirectives(),
  ],
  // 主题色与 naive-ui 对齐（方便用 unocss 写背景/边框时保持一致）
  theme: {
    colors: {
      // 这些会被 naive-ui 的主题变量覆盖（通过 var(--xxx)）
      // 这里只是给 unocss 的语义化命名，实际值由 naive-ui 主题决定
      bg: 'var(--n-color, #fff)',
      'bg-card': 'var(--n-card-color, #fff)',
      border: 'var(--n-border-color, #e0e0e0)',
      text: 'var(--n-text-color, #333)',
      'text-secondary': 'var(--n-text-color-2, #666)',
    },
  },
  // 自定义快捷类
  shortcuts: {
    'flex-center': 'flex items-center justify-center',
    'flex-between': 'flex items-center justify-between',
    'flex-col-center': 'flex flex-col items-center justify-center',
    'card-shadow': 'shadow-md shadow-black/5',
  },
  // 动态 class 绑定里的图标需要显式列出，否则 unocss 静态扫描看不到
  // 末来新增页面时，把用到的图标加到这里
  safelist: [
    'i-ion-moon',
    'i-ion-sunny',
    'i-ion-toggle',
    'i-ion-color-palette-outline',
    'i-ion-information-circle-outline',
    'i-ion-options-outline',
    'i-ion-folder-open-outline',
  ],
})
