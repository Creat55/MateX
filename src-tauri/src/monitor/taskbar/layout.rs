// =====================================================================
//  taskbar/layout.rs
//  ---------------------------------------------------------------------
//  GridLayout：纯函数式布局引擎。
//
//  支持混合 v1（1 cell）和 v2（2 cell 纵向）插件：
//   - Single：占 1 个 cell，按列优先填充（col-major）
//   - Double：占整列 2 个 cell（top + bottom）
//   - 当 Single 填了半列后遇到 Double，跳到下一列，保证 Double 纵向完整
//
//  所有 cell 尺寸参数由调用方传入（来自 DisplayState）。
// =====================================================================

use crate::monitor::plugin_manager::plugin::SafeMetricValue;

/// 一个 cell 的屏幕坐标。
#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 布局槽位：v1 插件 = Single（1 cell），v2 插件 = Double（2 cell 纵向）。
#[derive(Debug, Clone)]
pub enum LayoutSlot {
    /// v1：单个 cell
    Single(SafeMetricValue),
    /// v2：纵向 2 个 cell（top, bottom）
    Double(SafeMetricValue, SafeMetricValue),
}

/// 一列的布局结果：top 必有，bottom 仅 Double 时有。
#[derive(Debug, Clone, Copy)]
pub struct ColumnRects {
    pub top: Rect,
    pub bottom: Option<Rect>,
}

/// 布局结果：每列的 cell 位置 + label_gap。
pub struct MetricsLayout {
    pub columns: Vec<ColumnRects>,
    pub label_gap: i32,
}

/// 计算 slots 需要占用的列数（GRID_ROWS=2 固定）。
///
/// 填充规则：
///   - Single：放当前 (col, row)，row 递增，满 2 后换列
///   - Double：若 row≠0 则跳到下一列（留空半列），占整列后换列
///
/// 此函数供 compute_window_width 使用，避免把 slot 数当列数导致窗口过宽。
pub fn count_columns(slots: &[LayoutSlot]) -> usize {
    if slots.is_empty() {
        return 0;
    }
    let mut cols = 0usize;
    let mut row = 0usize;
    for slot in slots {
        match slot {
            LayoutSlot::Single(_) => {
                if row >= 2 {
                    row = 0;
                    cols += 1;
                }
                row += 1;
            }
            LayoutSlot::Double(_, _) => {
                if row != 0 {
                    // 半列留空，跳到下一列
                    cols += 1;
                    row = 0;
                }
                cols += 1;
                row = 0;
            }
        }
    }
    if row > 0 {
        cols += 1; // 最后一列未满
    }
    cols.max(1)
}

/// 把 slots 按列优先排列成 Grid，水平居中。
///
/// 填充规则（GRID_ROWS=2 固定）：
///   - Single：放当前 (col, row)，row 递增，满 2 后换列
///   - Double：若 row≠0 则跳到下一列（留空半列），占整列后换列
pub fn build_metrics_grid(
    slots: &[LayoutSlot],
    area_w: i32,
    area_h: i32,
    cell_w: i32,
    cell_h: i32,
    gap_x: i32,
    gap_y: i32,
    label_gap: i32,
) -> MetricsLayout {
    if slots.is_empty() {
        return MetricsLayout { columns: Vec::new(), label_gap: 0 };
    }

    let cols = count_columns(slots);

    let grid_w = cols as i32 * cell_w + (cols as i32 - 1).max(0) * gap_x;
    let grid_h = 2 * cell_h + gap_y; // 固定 2 行

    // 水平 / 垂直居中
    let offset_x = (area_w - grid_w).max(0) / 2;
    let offset_y = (area_h - grid_h).max(0) / 2;

    // 分配坐标
    let mut columns = Vec::with_capacity(slots.len());
    let mut col = 0i32;
    let mut cur_row = 0usize;

    for slot in slots {
        match slot {
            LayoutSlot::Single(_) => {
                if cur_row >= 2 {
                    cur_row = 0;
                    col += 1;
                }
                let x = offset_x + col * (cell_w + gap_x);
                let y = offset_y + cur_row as i32 * (cell_h + gap_y);
                columns.push(ColumnRects {
                    top: Rect { x, y, w: cell_w, h: cell_h },
                    bottom: None,
                });
                cur_row += 1;
            }
            LayoutSlot::Double(_, _) => {
                if cur_row != 0 {
                    // 半列留空，跳到下一列
                    col += 1;
                    cur_row = 0;
                }
                let x = offset_x + col * (cell_w + gap_x);
                let y_top = offset_y;
                let y_bot = offset_y + cell_h + gap_y;
                columns.push(ColumnRects {
                    top: Rect { x, y: y_top, w: cell_w, h: cell_h },
                    bottom: Some(Rect { x, y: y_bot, w: cell_w, h: cell_h }),
                });
                col += 1;
                cur_row = 0;
            }
        }
    }

    MetricsLayout { columns, label_gap }
}
