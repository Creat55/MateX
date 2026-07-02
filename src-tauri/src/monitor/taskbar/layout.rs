// =====================================================================
//  taskbar/layout.rs
//  ---------------------------------------------------------------------
//  GridLayout：纯函数式布局引擎。
//
//  按固定 rows 行、计算列数，填满 items 后水平居中。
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

/// 布局结果：每个 cell 位置 + label/value 间距。
pub struct MetricsLayout {
    pub cells: Vec<Rect>,
    pub label_gap: i32,
}

/// 把 items 按 rows 行排列成 Grid，水平居中。
///
/// 填充顺序：按列优先（col-major），即先填满第 1 列 2 行，再填第 2 列。
pub fn build_metrics_grid(
    items: &Vec<SafeMetricValue>,
    rows: usize,
    area_w: i32,
    area_h: i32,
    cell_w: i32,
    cell_h: i32,
    gap_x: i32,
    gap_y: i32,
    label_gap: i32,
) -> MetricsLayout {
    if items.is_empty() {
        return MetricsLayout { cells: Vec::new(), label_gap: 0 };
    }

    let cols = items.len().div_ceil(rows);

    let grid_w = cols as i32 * cell_w + (cols as i32 - 1).max(0) * gap_x;
    let grid_h = rows as i32 * cell_h + (rows as i32 - 1).max(0) * gap_y;

    // 水平 / 垂直居中
    let offset_x = (area_w - grid_w).max(0) / 2;
    let offset_y = (area_h - grid_h).max(0) / 2;

    let mut cells = Vec::with_capacity(items.len());
    for i in 0..items.len() {
        let row = i % rows;
        let col = i / rows;
        let x = offset_x + col as i32 * (cell_w + gap_x);
        let y = offset_y + row as i32 * (cell_h + gap_y);
        cells.push(Rect { x, y, w: cell_w, h: cell_h });
    }

    MetricsLayout { cells, label_gap }
}
