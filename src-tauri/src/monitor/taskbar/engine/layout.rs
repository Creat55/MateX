// =====================================================================
//  taskbar/engine/layout.rs
//  ---------------------------------------------------------------------
//  纯逻辑排版引擎：零图形依赖，可单测、可复用。
//
//  核心模型：
//    - 网格固定 2 行 × N 列（N 由 tile 总数动态增长）
//    - 每个 Tile 携带 GridRequest (rows ∈ {1,2}, cols ∈ {1,2,3})，共 6 种：
//        1×1 / 1×2 / 1×3 / 2×1 / 2×2 / 2×3
//    - v1 metric 隐式 1×1，v2 metric 由插件 PluginInfoV2.grid 声明 (cols ≤ 2)
//    - v3 metric 由插件 PluginInfoV3.grid 声明 (cols ≤ 3)
//    - tile 不可分割：必须一次性分配整个 rows×cols 的连续矩形
//
//  排版算法（贪心列优先扫描）：
//    对每个 tile，按 (col, row) 列优先顺序扫描整个网格，找首个能容纳
//    rows×cols 矩形的空闲位置，立即占位。理论最差 N×cols×rows 次比较，
//    对 ≤10 瓦片为常数级，确定性、零分配热点。
//
//  cell_rects 语义（V2Text 由 cells.len() 决定横跨合并）：
//    - len == rows*cols → 每格一段文本（满格布局）
//    - len == rows 且 cols==2 → 每行横跨 2 列放一段
//    - len == 1 → 整 tile 横跨所有格放一段
//    - 其他 → 降级取前 N 条，按满格位置摆放
// =====================================================================

use monitor_plugin_abi::GridRequest;

use super::{PixelRect, PlacedTile, Scene, Tile, TileContent};

/// 网格固定 2 行高。v2 的 rows ∈ {1,2} 都能塞下。
pub const GRID_ROWS: usize = 2;

/// 排版输入参数（所有尺寸已含 DPI 缩放，物理像素）。
#[derive(Clone, Copy)]
pub struct LayoutInput<'a> {
    pub tiles: &'a [Tile],
    /// 可用区域总宽高（已减去 padding）。
    pub area_w: i32,
    pub area_h: i32,
    /// 单元格宽 / 高（含内部 gap）。
    pub cell_w: i32,
    pub cell_h: i32,
    /// 单元格水平 / 垂直间距。
    pub gap_x: i32,
    pub gap_y: i32,
}

/// 占位图：每列 2 个 bool，true = 已被占用。
/// 列动态增长，懒初始化。
#[derive(Default)]
struct Occupancy {
    cols: Vec<[bool; GRID_ROWS]>,
}

impl Occupancy {
    #[inline]
    fn ensure_col(&mut self, col: usize) {
        while self.cols.len() <= col {
            self.cols.push([false; GRID_ROWS]);
        }
    }
    #[inline]
    fn is_free(&self, col: usize, row: usize) -> bool {
        self.cols.get(col).map_or(true, |c| !c[row])
    }
    fn mark(&mut self, col: usize, row: usize) {
        self.ensure_col(col);
        self.cols[col][row] = true;
    }
    fn total_cols(&self) -> usize {
        self.cols.len()
    }
}

/// 在占位图中找首个能容纳 cols×rows 矩形的位置。
///
/// 扫描顺序：列优先（col 外层，row 内层）。每个 col 试 row 0..=(GRID_ROWS-rows)。
/// `max_cols` 为扫描上限（安全阀），实际不会触及——is_free 对不存在的列返回 true，
/// 所以末尾总能找到空间。上限取 3 × tiles.len() + 1，保证每个 tile 最多 3 列时也够用。
fn find_placement(occ: &Occupancy, cols: usize, rows: usize, max_cols: usize) -> Option<(usize, usize)> {
    for col in 0..max_cols {
        // rows 上界：保证 row+rows <= GRID_ROWS
        for row in 0..=(GRID_ROWS - rows) {
            let mut all_free = true;
            for dc in 0..cols {
                for dr in 0..rows {
                    if !occ.is_free(col + dc, row + dr) {
                        all_free = false;
                        break;
                    }
                }
                if !all_free {
                    break;
                }
            }
            if all_free {
                return Some((col, row));
            }
        }
    }
    None
}

/// 标记整个 cols×rows 矩形为已占用。
fn place_tile(occ: &mut Occupancy, col: usize, row: usize, cols: usize, rows: usize) {
    for dc in 0..cols {
        for dr in 0..rows {
            occ.mark(col + dc, row + dr);
        }
    }
}

/// 仅统计需要的列数（不计算像素坐标）。供窗口宽度计算用，避免完整 layout 的开销。
///
/// 与 [`layout`] 使用同一占位算法，保证列数一致。
pub fn count_columns(tiles: &[Tile]) -> usize {
    if tiles.is_empty() {
        return 0;
    }
    let mut occ = Occupancy::default();
    // 安全阀：每个 tile 最多占 3 列，3 × tile 数 + 1 足够 find_placement 永不返回 None
    let max_cols = 3 * tiles.len() + 1;
    for tile in tiles {
        let cols = tile.grid.cols as usize;
        let rows = tile.grid.rows as usize;
        let (col, row) = find_placement(&occ, cols, rows, max_cols).unwrap_or_else(|| {
            // 兜底：放到网格末尾（扩展新列），保证 tile 总被计入
            let end = occ.total_cols();
            (end, 0)
        });
        place_tile(&mut occ, col, row, cols, rows);
    }
    occ.total_cols().max(1)
}

/// 主排版入口：把 tiles 排入 2 行网格，水平 + 垂直居中，输出像素坐标。
///
/// 输出的 [`Scene`] 每个 [`PlacedTile`] 包含：
///   - `rect`: 整个 tile 的外框（含内部 gap）。
///   - `cell_rects`: 实际显示格 rects，数量 = 显示段数（V1Text 固定 1 段；V2Text 由 cells.len() 决定）。
pub fn layout(input: LayoutInput) -> Scene {
    let LayoutInput { tiles, area_w, area_h, cell_w, cell_h, gap_x, gap_y } = input;

    if tiles.is_empty() || cell_w <= 0 || cell_h <= 0 {
        return Scene { tiles: Vec::new(), width: 0, height: 0 };
    }

    // ---- 1. 占位扫描，记录每个 tile 的 (col, row) ----
    let mut occ = Occupancy::default();
    let max_cols = 3 * tiles.len() + 1;
    let mut placements: Vec<(usize, usize)> = Vec::with_capacity(tiles.len());
    for tile in tiles {
        let cols = tile.grid.cols as usize;
        let rows = tile.grid.rows as usize;
        let (col, row) = find_placement(&occ, cols, rows, max_cols).unwrap_or_else(|| {
            // 兜底：放到网格末尾（扩展新列），与 count_columns 保持一致
            let end = occ.total_cols();
            (end, 0)
        });
        place_tile(&mut occ, col, row, cols, rows);
        placements.push((col, row));
    }

    let total_cols = occ.total_cols().max(1);

    // ---- 2. 算 grid 总尺寸，居中偏移 ----
    let grid_w = total_cols as i32 * cell_w + (total_cols as i32 - 1).max(0) * gap_x;
    let grid_h = GRID_ROWS as i32 * cell_h + (GRID_ROWS as i32 - 1) * gap_y;
    let offset_x = (area_w - grid_w).max(0) / 2;
    let offset_y = (area_h - grid_h).max(0) / 2;

    // ---- 3. 为每个 tile 算外框 + cell_rects ----
    let mut placed_tiles = Vec::with_capacity(tiles.len());
    for (tile, &(col, row)) in tiles.iter().zip(placements.iter()) {
        let cols = tile.grid.cols as i32;
        let rows = tile.grid.rows as i32;

        // 外框：从 (col, row) 起，跨越 cols × rows 的矩形
        let tile_x = offset_x + col as i32 * (cell_w + gap_x);
        let tile_y = offset_y + row as i32 * (cell_h + gap_y);
        let tile_w = cols * cell_w + (cols - 1).max(0) * gap_x;
        let tile_h = rows * cell_h + (rows - 1).max(0) * gap_y;
        let tile_rect = PixelRect { x: tile_x, y: tile_y, w: tile_w, h: tile_h };

        let cell_rects = compute_cell_rects(&tile.content, tile.grid, tile_rect, cell_w, cell_h, gap_x, gap_y);

        placed_tiles.push(PlacedTile { content: tile.content.clone(), rect: tile_rect, cell_rects });
    }

    Scene { tiles: placed_tiles, width: area_w, height: area_h }
}

/// 由 tile 内容 + 外框 + 单元格尺寸，算实际显示格 rects。
///
/// V2Text 横跨合并规则（按 cells.len() 判断）：
///   - len == rows*cols → 满格布局，每格一段
///   - len == rows 且 cols==2 → 每行横跨 2 列一段
///   - len == 1 → 整 tile 一段
///   - 其他 → 降级，取前 N 条按满格位置摆放
fn compute_cell_rects(content: &TileContent, grid: GridRequest, tile_rect: PixelRect, cell_w: i32, cell_h: i32, gap_x: i32, gap_y: i32) -> Vec<PixelRect> {
    let rows = grid.rows as usize;
    let cols = grid.cols as usize;
    let total = rows * cols;

    match content {
        TileContent::V1Text { .. } | TileContent::V3Custom { .. } => {
            // v1 始终 1×1 单元格；v3 Custom 把整 tile 交给插件自绘
            vec![tile_rect]
        }
        TileContent::V2Text { cells, .. } => {
            let n = cells.len();
            // 情况 A：满格（每格一段）
            if n == total {
                grid_cell_rects(tile_rect, rows, cols, cell_w, cell_h, gap_x, gap_y, total)
            }
            // 情况 B：每行横跨（cols==2，每行一段）
            else if n == rows && cols == 2 {
                row_span_rects(tile_rect, rows, cell_h, gap_y, tile_rect.w)
            }
            // 情况 C：整 tile 横跨（1 段铺满）
            else if n == 1 {
                vec![tile_rect]
            }
            // 情况 D：降级，取前 min(n, total) 条按满格位置摆放
            else {
                let take = n.min(total);
                grid_cell_rects(tile_rect, rows, cols, cell_w, cell_h, gap_x, gap_y, take)
            }
        }
    }
}

/// 满格布局：前 `take` 个单元格，按 (r, c) 行优先填充。
fn grid_cell_rects(tile_rect: PixelRect, rows: usize, cols: usize, cell_w: i32, cell_h: i32, gap_x: i32, gap_y: i32, take: usize) -> Vec<PixelRect> {
    let mut out = Vec::with_capacity(take);
    'outer: for r in 0..rows {
        for c in 0..cols {
            if out.len() >= take {
                break 'outer;
            }
            out.push(PixelRect { x: tile_rect.x + c as i32 * (cell_w + gap_x), y: tile_rect.y + r as i32 * (cell_h + gap_y), w: cell_w, h: cell_h });
        }
    }
    out
}

/// 每行横跨：每行一个 rect，宽 = span_w，高 = cell_h。
fn row_span_rects(tile_rect: PixelRect, rows: usize, cell_h: i32, gap_y: i32, span_w: i32) -> Vec<PixelRect> {
    let mut out = Vec::with_capacity(rows);
    for r in 0..rows {
        out.push(PixelRect { x: tile_rect.x, y: tile_rect.y + r as i32 * (cell_h + gap_y), w: span_w, h: cell_h });
    }
    out
}

// =====================================================================
//  单元测试（纯逻辑，无图形依赖）
// =====================================================================
#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::taskbar::engine::{Align, Tile};
    use monitor_plugin_abi::v3::{HostTarget, PluginRenderFn};

    fn v1_tile(key: &str) -> Tile {
        Tile::v1("L", 0.0, 0, "%", 0).with_key(key)
    }

    fn v2_tile(key: &str, rows: u8, cols: u8, cells: Vec<&str>) -> Tile {
        let grid = GridRequest { rows, cols };
        Tile::v2(cells.into_iter().map(String::from).collect(), grid, Align::Left, 0).with_key(key)
    }

    /// v3 测试用的空 render_fn（不会被 layout/count_columns 调用）
    unsafe extern "C" fn dummy_render(_target: *const HostTarget, _rect: *const f32, _dpi: f32) {}

    fn v3_tile(key: &str, rows: u8, cols: u8) -> Tile {
        let grid = GridRequest { rows, cols };
        Tile::v3(dummy_render as PluginRenderFn, grid, key).with_key(key)
    }

    const INPUT: LayoutInput = LayoutInput { tiles: &[], area_w: 200, area_h: 40, cell_w: 96, cell_h: 18, gap_x: 4, gap_y: 2 };

    fn build(tiles: &[Tile]) -> Scene {
        layout(LayoutInput { tiles, ..INPUT })
    }

    #[test]
    fn empty_tiles_produces_empty_scene() {
        let s = build(&[]);
        assert!(s.tiles.is_empty());
        assert_eq!(s.width, 0);
        assert_eq!(s.height, 0);
    }

    #[test]
    fn v1_tiles_fill_column_major() {
        // 4 个 v1: 应排成 2 列 × 2 行
        let tiles = [v1_tile("a"), v1_tile("b"), v1_tile("c"), v1_tile("d")];
        assert_eq!(count_columns(&tiles), 2);

        let s = build(&tiles);
        assert_eq!(s.tiles.len(), 4);
        // a 在 (0,0), b 在 (0,1), c 在 (1,0), d 在 (1,1)
        assert_eq!(s.tiles[0].rect.x, s.tiles[2].rect.x - 96 - 4); // a.x = c.x - cell_w - gap_x
        assert_eq!(s.tiles[0].rect.y, s.tiles[1].rect.y - 18 - 2); // a.y = b.y - cell_h - gap_y
    }

    #[test]
    fn v2_2x1_skips_half_filled_column() {
        // 1×1, 2×1, 1×1: 第一个 1×1 占 (0,0)，2×1 必须整列空 → 跳到 col 1，
        // 第二个 1×1 回填 (0,1)
        let tiles = [v1_tile("a"), v2_tile("b", 2, 1, vec!["x", "y"]), v1_tile("c")];
        assert_eq!(count_columns(&tiles), 2);

        let s = build(&tiles);
        // a @ (0,0)，c @ (0,1)，b @ (1, 0..1)
        assert_eq!(s.tiles[0].rect.x, s.tiles[2].rect.x); // a.x == c.x（同列）
        assert_ne!(s.tiles[0].rect.x, s.tiles[1].rect.x); // a.x != b.x（不同列）
                                                          // b 是 2×1，cell_rects 应为 2 个
        assert_eq!(s.tiles[1].cell_rects.len(), 2);
    }

    #[test]
    fn v2_1x2_spans_two_columns() {
        // 1×2: 占 1 行 2 列。cells.len()=1 → 整 tile 横跨
        let tiles = [v2_tile("a", 1, 2, vec!["single"])];
        assert_eq!(count_columns(&tiles), 2);

        let s = build(&tiles);
        assert_eq!(s.tiles[0].cell_rects.len(), 1); // 单段横跨
        let cell = &s.tiles[0].cell_rects[0];
        assert_eq!(cell.w, 96 * 2 + 4); // 跨 2 列含中间 gap
    }

    #[test]
    fn v2_2x2_fills_full_block() {
        let tiles = [v2_tile("a", 2, 2, vec!["a", "b", "c", "d"])];
        assert_eq!(count_columns(&tiles), 2);

        let s = build(&tiles);
        assert_eq!(s.tiles[0].cell_rects.len(), 4); // 满格布局

        // 验证 4 个 cell 位置（grid_cell_rects 按行优先填充：r 外层, c 内层）
        // 2×2 满格：r0=(c0,r0), r1=(c1,r0), r2=(c0,r1), r3=(c1,r1)
        let r0 = &s.tiles[0].cell_rects[0];
        let r1 = &s.tiles[0].cell_rects[1];
        let r2 = &s.tiles[0].cell_rects[2];
        let r3 = &s.tiles[0].cell_rects[3];
        assert_eq!(r0.x, r2.x); // 同列 c0
        assert_eq!(r1.x, r3.x); // 同列 c1
        assert_ne!(r0.x, r1.x); // 不同列
        assert_eq!(r0.y, r1.y); // 同行 r0
        assert_eq!(r2.y, r3.y); // 同行 r1
    }

    #[test]
    fn v2_row_span_when_cells_eq_rows_and_cols_2() {
        // 2×2 但 cells.len()==2 → 每行横跨 2 列
        let tiles = [v2_tile("a", 2, 2, vec!["top", "bot"])];
        let s = build(&tiles);
        assert_eq!(s.tiles[0].cell_rects.len(), 2); // 2 行各 1 段
        let r0 = &s.tiles[0].cell_rects[0];
        let r1 = &s.tiles[0].cell_rects[1];
        assert_eq!(r0.w, 96 * 2 + 4); // 横跨
        assert_eq!(r1.w, 96 * 2 + 4);
        assert_ne!(r0.y, r1.y); // 不同行
    }

    #[test]
    fn v2_degrade_when_cells_mismatch() {
        // 2×2 但 cells.len()==3 → 降级取前 3 条按满格位置
        let tiles = [v2_tile("a", 2, 2, vec!["a", "b", "c"])];
        let s = build(&tiles);
        assert_eq!(s.tiles[0].cell_rects.len(), 3);
    }

    // ---- v3 插件测试 ----

    #[test]
    fn v3_2x2_alone_counts_two_columns() {
        // 单个 v3 2×2：占 2 列
        let tiles = [v3_tile("mp", 2, 2)];
        assert_eq!(count_columns(&tiles), 2);

        let s = build(&tiles);
        assert_eq!(s.tiles.len(), 1);
        assert_eq!(s.tiles[0].cell_rects.len(), 1); // V3Custom → 整 tile 一个 rect
        assert_eq!(s.tiles[0].rect.w, 96 * 2 + 4); // 跨 2 列含 gap
    }

    #[test]
    fn v3_2x2_after_v1_tiles_is_counted() {
        // 3 个 v1 + v3 2×2：v1 填 col 0(2个) + col 1(1个)，v3 需 2×2 空间 → col 2-3
        // total_cols = 4（v3 必须被算入）
        let tiles = [v1_tile("a"), v1_tile("b"), v1_tile("c"), v3_tile("mp", 2, 2)];
        assert_eq!(count_columns(&tiles), 4);

        let s = build(&tiles);
        assert_eq!(s.tiles.len(), 4);
        // v3 tile 应在 col 2（前 2 列被 v1 占满，第 3 个 v1 在 col 2 row 0，v3 跳到 col 3）
        // 实际：a(0,0) b(0,1) c(1,0) → col 0 满, col 1 半 → v3 2×2 需整块 → col 2
        // 等等，c 在 (1,0)，col 1 的 (1,1) 空，但 v3 需 2 列全空 → col 2
        let v3 = &s.tiles[3];
        let v1_c = &s.tiles[2];
        assert!(v3.rect.x > v1_c.rect.x); // v3 在 c 右侧
    }

    #[test]
    fn v3_2x3_spans_three_columns() {
        // v3 2×3：占 2 行 3 列
        let tiles = [v3_tile("wide", 2, 3)];
        assert_eq!(count_columns(&tiles), 3);

        let s = build(&tiles);
        assert_eq!(s.tiles[0].rect.w, 96 * 3 + 4 * 2); // 3 列 + 2 个 gap
    }

    #[test]
    fn v3_1x3_after_v1_fills_correctly() {
        // v1 + v3 1×3：v1 在 (0,0)，v3 需 1 行 3 列
        // v3 不能从 col 0 row 0 开始（(0,0) 被占）
        // → row 1, col 0: (0,1) free, (1,1) free, (2,1) free → (0, 1)
        let tiles = [v1_tile("a"), v3_tile("wide", 1, 3)];
        assert_eq!(count_columns(&tiles), 3);

        let s = build(&tiles);
        assert_eq!(s.tiles.len(), 2);
        // v1 在 row 0，v3 在 row 1，同起始 x
        assert_eq!(s.tiles[0].rect.x, s.tiles[1].rect.x);
        assert_ne!(s.tiles[0].rect.y, s.tiles[1].rect.y); // 不同行
    }

    #[test]
    fn v3_mixed_with_v1_and_v2_all_counted() {
        // 混合：v1, v2 2×1, v3 2×2 — 全部应被算入
        let tiles = [v1_tile("a"), v2_tile("b", 2, 1, vec!["x", "y"]), v3_tile("c", 2, 2)];
        // a(0,0), b 需 2×1 → col 1, v3 需 2×2 → col 2-3
        assert_eq!(count_columns(&tiles), 4);

        let s = build(&tiles);
        assert_eq!(s.tiles.len(), 3);
    }
}
