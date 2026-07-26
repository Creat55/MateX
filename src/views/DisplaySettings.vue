<script setup lang="ts">
import { onMounted, computed } from 'vue'
import { useI18n } from 'vue-i18n'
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

const { t } = useI18n()
const store = useDisplayStore()
const message = useMessage()

const dirty = computed(() => store.dirty)
const p = computed(() => store.pending)

onMounted(() => {
  store.load().catch((e) => {
    message.error(t('toast.display_load_failed', [e]))
  })
})

// ---- 字体选项（Windows 常见可用字体）----
// 前 6 项中文字体名需随语言切换；后 4 项纯英文无需翻译
const fontOptions = computed(() => [
  { label: t('font.yahei'), value: 'Microsoft YaHei' },
  { label: t('font.yahei_ui'), value: 'Microsoft YaHei UI' },
  { label: t('font.simsun'), value: 'SimSun' },
  { label: t('font.simhei'), value: 'SimHei' },
  { label: t('font.kaiti'), value: 'KaiTi' },
  { label: t('font.dengxian'), value: 'DengXian' },
  { label: 'Consolas', value: 'Consolas' },
  { label: 'Courier New', value: 'Courier New' },
  { label: 'Segoe UI', value: 'Segoe UI' },
  { label: 'Arial', value: 'Arial' },
])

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
    message.success(t('toast.display_saved'))
  } catch (e) {
    message.error(t('toast.save_failed', [e]))
  }
}

function handleReset() {
  store.reset()
  message.info(t('toast.undone'))
}
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题 + 操作区（与指标开关页一致） -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">{{ t('display.title') }}</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          {{ t('display.subtitle') }}
        </p>
      </div>
      <NSpace>
        <NButton :disabled="!dirty || store.saving" @click="handleReset">{{ t('common.undo') }}</NButton>
        <NButton type="primary" :loading="store.saving" :disabled="!dirty" @click="handleSave">
          {{ t('common.save') }}
        </NButton>
      </NSpace>
    </div>

    <!-- 内容区 -->
    <div class="flex-1 overflow-auto pr-1">
      <NSpin :show="store.loading">
        <div v-if="p" class="grid grid-cols-1 lg:grid-cols-2 gap-4">
          <!-- ==================== 定位模式 ==================== -->
          <NCard :title="t('display.positioning')" size="small" class="card-shadow">
            <template #header-extra>
              <span class="text-xs text-[var(--n-text-color-3)]">{{ t('display.h_reference') }}</span>
            </template>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.taskbar_pos') }}</div>
                <div class="desc">{{ t('display.taskbar_pos_desc') }}</div>
              </div>
              <div class="ctrl justify-end">
                <NRadioGroup :value="p.position_mode" @update:value="(v: string) => setField('position_mode', v as never)">
                  <NRadio value="icons">{{ t('display.icons_left') }}</NRadio>
                  <NRadio value="tray">{{ t('display.tray_left') }}</NRadio>
                </NRadioGroup>
              </div>
            </div>
            <div class="desc-block">
              <span v-if="p.position_mode === 'icons'">{{ t('display.win11_tip') }}</span>
              <span v-else>{{ t('display.legacy_tip') }}</span>
            </div>
          </NCard>

          <!-- ==================== 位置偏移 ==================== -->
          <NCard :title="t('display.offset')" size="small" class="card-shadow">
            <template #header-extra>
              <span class="text-xs text-[var(--n-text-color-3)]">{{ t('display.offset_desc') }}</span>
            </template>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.x_offset') }}</div>
                <div class="desc">{{ t('display.x_offset_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.window_x_offset" :min="-200" :max="200" :step="1" class="slider" @update:value="(v: number) => setField('window_x_offset', v as never)" />
                <NInputNumber :value="p.window_x_offset" :min="-200" :max="200" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('window_x_offset', v, 0)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.y_offset') }}</div>
                <div class="desc">{{ t('display.y_offset_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.window_y_offset" :min="-50" :max="50" :step="1" class="slider" @update:value="(v: number) => setField('window_y_offset', v as never)" />
                <NInputNumber :value="p.window_y_offset" :min="-50" :max="50" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('window_y_offset', v, 0)" />
                <span class="unit">px</span>
              </div>
            </div>
          </NCard>

          <!-- ==================== 单元格布局 ==================== -->
          <NCard :title="t('display.cell_layout')" size="small" class="card-shadow">
            <template #header-extra>
              <span class="text-xs text-[var(--n-text-color-3)]">{{ t('display.cell_layout_hint') }}</span>
            </template>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.label_width') }}</div>
                <div class="desc">{{ t('display.label_width_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.label_width" :min="20" :max="60" :step="1" class="slider" @update:value="(v: number) => setField('label_width', v as never)" />
                <NInputNumber :value="p.label_width" :min="20" :max="60" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('label_width', v, 36)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.label_gap') }}</div>
                <div class="desc">{{ t('display.label_gap_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.label_gap" :min="0" :max="20" :step="1" class="slider" @update:value="(v: number) => setField('label_gap', v as never)" />
                <NInputNumber :value="p.label_gap" :min="0" :max="20" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('label_gap', v, 4)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.value_width') }}</div>
                <div class="desc">{{ t('display.value_width_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.value_width" :min="30" :max="100" :step="1" class="slider" @update:value="(v: number) => setField('value_width', v as never)" />
                <NInputNumber :value="p.value_width" :min="30" :max="100" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('value_width', v, 56)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row readonly">
              <div class="info">
                <div class="label">{{ t('display.cell_total') }}</div>
                <div class="desc">{{ t('display.cell_total_desc') }}</div>
              </div>
              <div class="ctrl">
                <NTag size="small" :bordered="false" type="info" class="num center">{{ cellWidth }} px</NTag>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.cell_height') }}</div>
                <div class="desc">{{ t('display.cell_height_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.cell_height" :min="12" :max="30" :step="1" class="slider" @update:value="(v: number) => setField('cell_height', v as never)" />
                <NInputNumber :value="p.cell_height" :min="12" :max="30" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('cell_height', v, 18)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.h_gap') }}</div>
                <div class="desc">{{ t('display.h_gap_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.cell_gap_x" :min="0" :max="20" :step="1" class="slider" @update:value="(v: number) => setField('cell_gap_x', v as never)" />
                <NInputNumber :value="p.cell_gap_x" :min="0" :max="20" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('cell_gap_x', v, 4)" />
                <span class="unit">px</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.v_gap') }}</div>
                <div class="desc">{{ t('display.v_gap_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.cell_gap_y" :min="0" :max="10" :step="1" class="slider" @update:value="(v: number) => setField('cell_gap_y', v as never)" />
                <NInputNumber :value="p.cell_gap_y" :min="0" :max="10" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('cell_gap_y', v, 2)" />
                <span class="unit">px</span>
              </div>
            </div>
          </NCard>

          <!-- ==================== 字体 ==================== -->
          <NCard :title="t('display.font')" size="small" class="card-shadow">
            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.font_family') }}</div>
                <div class="desc">{{ t('display.font_family_desc') }}</div>
              </div>
              <div class="ctrl justify-end">
                <NSelect :value="p.font_family" :options="fontOptions" size="small" class="font-select" @update:value="(v: string) => setField('font_family', v as never)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.font_size') }}</div>
                <div class="desc">{{ t('display.font_size_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.font_size" :min="8" :max="20" :step="1" class="slider" @update:value="(v: number) => setField('font_size', v as never)" />
                <NInputNumber :value="p.font_size" :min="8" :max="20" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('font_size', v, 12)" />
                <span class="unit">px</span>
              </div>
            </div>
          </NCard>

          <!-- ==================== 颜色与阈值 ==================== -->
          <NCard :title="t('display.color_threshold')" size="small" class="card-shadow">
            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.normal_text') }}</div>
                <div class="desc">{{ t('display.normal_text_desc') }}</div>
              </div>
              <div class="ctrl justify-end">
                <NColorPicker :value="p.text_color" :modes="['hex']" :show-alpha="false" size="small" class="color" @update:value="(v: string) => setColor('text_color', v)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.label_color') }}</div>
                <div class="desc">{{ t('display.label_color_desc') }}</div>
              </div>
              <div class="ctrl justify-end">
                <NColorPicker :value="p.label_color" :modes="['hex']" :show-alpha="false" size="small" class="color" @update:value="(v: string) => setColor('label_color', v)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.warn_color') }}</div>
                <div class="desc">{{ t('display.warn_color_desc') }}</div>
              </div>
              <div class="ctrl justify-end">
                <NColorPicker :value="p.warn_color" :modes="['hex']" :show-alpha="false" size="small" class="color" @update:value="(v: string) => setColor('warn_color', v)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.danger_color') }}</div>
                <div class="desc">{{ t('display.danger_color_desc') }}</div>
              </div>
              <div class="ctrl justify-end">
                <NColorPicker :value="p.danger_color" :modes="['hex']" :show-alpha="false" size="small" class="color" @update:value="(v: string) => setColor('danger_color', v)" />
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.warn_threshold') }}</div>
                <div class="desc">{{ t('display.warn_threshold_desc') }}</div>
              </div>
              <div class="ctrl">
                <NSlider :value="p.warn_level" :min="0" :max="Math.max(0, p.danger_level - 1)" :step="1" class="slider" @update:value="(v: number) => setField('warn_level', v as never)" />
                <NInputNumber :value="p.warn_level" :min="0" :max="99" :step="1" size="small" class="num" @update:value="(v: number | null) => setNumber('warn_level', v, 50)" />
                <span class="unit">%</span>
              </div>
            </div>

            <div class="row">
              <div class="info">
                <div class="label">{{ t('display.danger_threshold') }}</div>
                <div class="desc">{{ t('display.danger_threshold_desc') }}</div>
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
