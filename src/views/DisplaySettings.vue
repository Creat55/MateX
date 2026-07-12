<script setup lang="ts">
import { onMounted, computed } from 'vue'
import {
  NCard,
  NSlider,
  NInputNumber,
  NColorPicker,
  NSelect,
  NButton,
  NSpace,
  NSpin,
  NTag,
  NRadioGroup,
  NRadio,
  useMessage,
} from 'naive-ui'
import { useDisplayStore } from '@/stores/display'
import { normalizeHexColor, type DisplayState } from '@/api'

const store = useDisplayStore()
const message = useMessage()

const dirty = computed(() => store.dirty)
const p = computed(() => store.pending)

onMounted(() => {
  store.load().catch((e) => {
    message.error(`加载显示设置失败：${e}`)
  })
})

// ---- 字体选项（Windows 常见可用字体）----
const fontOptions = [
  { label: '微软雅黑 (Microsoft YaHei)', value: 'Microsoft YaHei' },
  { label: '微软雅黑 UI (Microsoft YaHei UI)', value: 'Microsoft YaHei UI' },
  { label: '宋体 (SimSun)', value: 'SimSun' },
  { label: '黑体 (SimHei)', value: 'SimHei' },
  { label: '楷体 (KaiTi)', value: 'KaiTi' },
  { label: '等线 (DengXian)', value: 'DengXian' },
  { label: 'Consolas', value: 'Consolas' },
  { label: 'Courier New', value: 'Courier New' },
  { label: 'Segoe UI', value: 'Segoe UI' },
  { label: 'Arial', value: 'Arial' },
]

function setField<K extends keyof DisplayState>(field: K, value: DisplayState[K]) {
  if (store.pending) store.pending[field] = value
}

function setNumber(field: keyof DisplayState, v: number | null, fallback: number) {
  setField(field, (v ?? fallback) as never)
}

function setColor(field: 'text_color' | 'label_color' | 'warn_color' | 'danger_color', v: string) {
  setField(field, normalizeHexColor(v))
}

const cellWidth = computed(() => {
  if (!p.value) return 0
  return p.value.label_width + p.value.label_gap + p.value.value_width
})

async function handleSave() {
  try {
    await store.save()
    message.success('已保存，任务栏已实时更新')
  } catch (e) {
    message.error(`保存失败：${e}`)
  }
}

function handleReset() {
  store.reset()
  message.info('已撤销修改')
}
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题 + 操作区（与指标开关页一致） -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">窗口调整</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          调整任务栏窗口的位置、单元格、字体与颜色（保存后实时生效）
        </p>
      </div>
      <NSpace>
        <NButton :disabled="!dirty || store.saving" @click="handleReset">撤销</NButton>
        <NButton type="primary" :loading="store.saving" :disabled="!dirty" @click="handleSave">
          保存
        </NButton>
      </NSpace>
    </div>

    <!-- 内容区 -->
    <div class="flex-1 overflow-auto pr-1">
      <NSpin :show="store.loading">
        <div v-if="p" class="grid grid-cols-1 lg:grid-cols-2 gap-4">
          <!-- ==================== 定位模式 ==================== -->
          <NCard title="定位模式" size="small" class="card-shadow">
            <template #header-extra>
              <span class="text-xs text-[var(--n-text-color-3)]">水平定位基准</span>
            </template>

            <div class="row">
              <div class="info">
                <div class="label">任务栏定位</div>
                <div class="desc">窗口在任务栏中的水平锚点</div>
              </div>
              <div class="ctrl justify-end">
                <NRadioGroup :value="p.position_mode" @update:value="(v: string) => setField('position_mode', v as never)">
                  <NRadio value="icons">图标区左侧</NRadio>
                  <NRadio value="tray">托盘区左侧</NRadio>
                </NRadioGroup>
              </div>
            </div>
            <div class="desc-block">
              <span v-if="p.position_mode === 'icons'">推荐 Win11 居中方案：窗口位于应用图标区左侧、Start 按钮旁</span>
              <span v-else>推荐老版本 Windows 7/8/10：窗口位于系统托盘区左侧</span>
            </div>
          </NCard>

          <!-- ==================== 位置偏移 ==================== -->
          <NCard title="位置偏移" size="small" class="card-shadow">
            <template #header-extra>
              <span class="text-xs text-[var(--n-text-color-3)]">微调窗口位置</span>
            </template>

            <div class="row">
              <div class="info">
                <div class="label">横向偏移</div>
                <div class="desc">正值右移，负值左移</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.window_x_offset" :min="-200" :max="200" :step="1" class="slider" @update:value="(v: number) => setField('window_x_offset', v as never)" />
                <NInputNumber :value="p.window_x_offset" :min="-200" :max="200" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('window_x_offset', v, 0)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">纵向偏移</div>
                <div class="desc">正值下移，负值上移</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.window_y_offset" :min="-50" :max="50" :step="1" class="slider" @update:value="(v: number) => setField('window_y_offset', v as never)" />
                <NInputNumber :value="p.window_y_offset" :min="-50" :max="50" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('window_y_offset', v, 0)" />
                <span class="unit">px</span>
              </div>
            </div>
          </NCard>

          <!-- ==================== 单元格布局 ==================== -->
          <NCard title="单元格布局" size="small" class="card-shadow">
            <template #header-extra>
              <span class="text-xs text-[var(--n-text-color-3)]">[label][gap][value]</span>
            </template>

            <div class="row">
              <div class="info">
                <div class="label">label 宽度</div>
                <div class="desc">标签段宽度</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.label_width" :min="20" :max="60" :step="1" class="slider" @update:value="(v: number) => setField('label_width', v as never)" />
                <NInputNumber :value="p.label_width" :min="20" :max="60" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('label_width', v, 36)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">label 间距</div>
                <div class="desc">label 与 value 之间</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.label_gap" :min="0" :max="20" :step="1" class="slider" @update:value="(v: number) => setField('label_gap', v as never)" />
                <NInputNumber :value="p.label_gap" :min="0" :max="20" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('label_gap', v, 4)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">value 宽度</div>
                <div class="desc">数值+单位段</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.value_width" :min="30" :max="100" :step="1" class="slider" @update:value="(v: number) => setField('value_width', v as never)" />
                <NInputNumber :value="p.value_width" :min="30" :max="100" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('value_width', v, 56)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row readonly">
              <div class="info">
                <div class="label">单元格总宽</div>
                <div class="desc">= label + gap + value</div>
              </div>
              <div class="ctrl">
                <NTag size="small" :bordered="false" type="info" class="num center">{{ cellWidth }} px</NTag>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">单元格高度</div>
                <div class="desc">每行高度</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.cell_height" :min="12" :max="30" :step="1" class="slider" @update:value="(v: number) => setField('cell_height', v as never)" />
                <NInputNumber :value="p.cell_height" :min="12" :max="30" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('cell_height', v, 18)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">水平间距</div>
                <div class="desc">单元格之间水平</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.cell_gap_x" :min="0" :max="20" :step="1" class="slider" @update:value="(v: number) => setField('cell_gap_x', v as never)" />
                <NInputNumber :value="p.cell_gap_x" :min="0" :max="20" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('cell_gap_x', v, 4)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">垂直间距</div>
                <div class="desc">两行之间</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.cell_gap_y" :min="0" :max="10" :step="1" class="slider" @update:value="(v: number) => setField('cell_gap_y', v as never)" />
                <NInputNumber :value="p.cell_gap_y" :min="0" :max="10" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('cell_gap_y', v, 2)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">左右内边距</div>
                <div class="desc">窗口左右内边距</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.padding" :min="0" :max="20" :step="1" class="slider" @update:value="(v: number) => setField('padding', v as never)" />
                <NInputNumber :value="p.padding" :min="0" :max="20" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('padding', v, 2)" />
                <span class="unit">px</span>
              </div>
            </div>
          </NCard>

          <!-- ==================== 字体 ==================== -->
          <NCard title="字体" size="small" class="card-shadow">
            <div class="row">
              <div class="info">
                <div class="label">字体族</div>
                <div class="desc">任务栏文本字体</div>
              </div>
              <div class="ctrl justify-end">
                <NSelect :value="p.font_family" :options="fontOptions" size="small" class="font-select" @update:value="(v: string) => setField('font_family', v as never)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">字号</div>
                <div class="desc">按 DPI 自动缩放</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.font_size" :min="8" :max="20" :step="1" class="slider" @update:value="(v: number) => setField('font_size', v as never)" />
                <NInputNumber :value="p.font_size" :min="8" :max="20" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('font_size', v, 12)" />
                <span class="unit">px</span>
              </div>
            </div>
          </NCard>

          <!-- ==================== 颜色与阈值 ==================== -->
          <NCard title="颜色与告警阈值" size="small" class="card-shadow">
            <div class="row">
              <div class="info">
                <div class="label">正常文本</div>
                <div class="desc">value 默认颜色</div>
              </div>
              <div class="ctrl justify-end">
                <NColorPicker :value="p.text_color" :modes="['hex']" :show-alpha="false" size="small" class="color" @update:value="(v: string) => setColor('text_color', v)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">label 标签</div>
                <div class="desc">标签文本颜色</div>
              </div>
              <div class="ctrl justify-end">
                <NColorPicker :value="p.label_color" :modes="['hex']" :show-alpha="false" size="small" class="color" @update:value="(v: string) => setColor('label_color', v)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">告警色</div>
                <div class="desc">超过告警阈值</div>
              </div>
              <div class="ctrl justify-end">
                <NColorPicker :value="p.warn_color" :modes="['hex']" :show-alpha="false" size="small" class="color" @update:value="(v: string) => setColor('warn_color', v)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">危险色</div>
                <div class="desc">超过危险阈值</div>
              </div>
              <div class="ctrl justify-end">
                <NColorPicker :value="p.danger_color" :modes="['hex']" :show-alpha="false" size="small" class="color" @update:value="(v: string) => setColor('danger_color', v)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">告警阈值</div>
                <div class="desc">超过此值显示告警色</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.warn_level" :min="0" :max="Math.max(0, p.danger_level - 1)" :step="1" class="slider" @update:value="(v: number) => setField('warn_level', v as never)" />
                <NInputNumber :value="p.warn_level" :min="0" :max="99" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('warn_level', v, 50)" />
                <span class="unit">%</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">危险阈值</div>
                <div class="desc">超过此值显示危险色</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.danger_level" :min="Math.min(100, p.warn_level + 1)" :max="100" :step="1" class="slider" @update:value="(v: number) => setField('danger_level', v as never)" />
                <NInputNumber :value="p.danger_level" :min="1" :max="100" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('danger_level', v, 80)" />
                <span class="unit">%</span>
              </div>
            </div>
          </NCard>
        </div>
      </NSpin>
    </div>
  </div>
</template>

<style scoped>
.row {
  display: flex;
  align-items: center;
  gap: 16px;
  padding: 8px 12px;
  border-radius: 6px;
  transition: background-color 0.2s;
}

.row+.row {
  margin-top: 2px;
}

.row:hover {
  background-color: var(--n-color-hover);
}

.info {
  width: 140px;
  flex-shrink: 0;
}

.label {
  font-size: 13px;
  font-weight: 500;
}

.desc {
  font-size: 11px;
  color: var(--n-text-color-3);
  margin-top: 2px;
}

.ctrl {
  display: flex;
  align-items: center;
  gap: 10px;
  flex: 1;
  min-width: 0;
}

.justify-end {
  justify-content: flex-end;
}

.slider {
  flex: 1;
  min-width: 100px;
}

.num {
  width: 110px;
  flex-shrink: 0;
}

.center {
  justify-content: center;
}

.unit {
  width: 24px;
  flex-shrink: 0;
  font-size: 11px;
  color: var(--n-text-color-3);
  text-align: center;
}

.font-select {
  width: 240px;
}

.color {
  width: 160px;
  flex-shrink: 0;
}

.readonly {
  background-color: var(--n-color-hover);
  opacity: 0.7;
}

.desc-block {
  margin-top: 8px;
  padding: 8px 12px;
  font-size: 12px;
  color: var(--n-text-color-3);
  background-color: var(--n-color-hover);
  border-radius: 6px;
}
</style>
