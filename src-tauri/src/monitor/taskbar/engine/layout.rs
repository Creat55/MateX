// =====================================================================
//  taskbar/engine/layout.rs
//  ---------------------------------------------------------------------
//  纯逻辑排版引擎：零图形依赖，可单测、可复用。
//
//  职责边界
//  --------
//  本模块只负责「占位」——把 cells 排入 2 行 N 列网格，输出每个 cell
//  的网格坐标 (col, row) 和总列数。不涉及像素坐标、DPI 缩放、居中偏移、
//  rect 切分等渲染层关注的问题（这些由 render/d2d.rs 负责）。
//
//  网格模型
//  --------
//  固定 2 行高，列数随 cell 数量动态增长。每个 Cell 携带 GridRequest
//  声明自己占多少行多少列，合法组合共 6 种：
//
//      1×1   1×2   1×3
//      2×1   2×2   2×3
//
//  v1 metric 隐式 1×1；v2 metric 由 PluginInfoV2.grid 声明（cols ≤ 2）；
//  v3 metric 由 PluginInfoV3.grid 声明（cols ≤ 3）。
//  cell 不可分割：必须一次性分配整个 rows×cols 的连续矩形。
//
//  两阶段排版算法
//  --------------
//  阶段 1（贪心列优先扫描）：对所有 non-overlay tiles 按现有算法排版，
//    得到基础 layout（每个 tile 的网格坐标）。
//
//  阶段 2（覆盖匹配）：对每个 overlay tile，在已排好的网格中找一块
//    rows×cols 的连续矩形，要求矩形内所有 cell 都是 v1 且未被覆盖。
//    找到后：标记这些 v1 cell 为 suppressed（本帧不渲染），overlay
//    占用此位置（grid 坐标 = 矩形左上角）。
//    找不到：降级为普通 tile，走贪心扫描新起一列。
//
//  自愈机制：overlay 插件 fetch 返回 false 时不产生 tile → layout 中
//    无 overlay → v1 cell 不被标记 suppressed → 自动恢复显示。
//
//  缓存策略
//  --------
//  layout / count_columns 会在 window_proc 多处高频调用，模块内部维护
//  全局 Occupancy + LayoutCache：
//    1. 结构指纹 = 每个 cell 的 (rows, cols, is_overlay) 序列。
//    2. 指纹匹配 → 直接返回缓存的 Layout（零计算）。
//    3. 指纹不匹配 → 清空 Occupancy → 重新排版 → 更新缓存。
//  文本/数值变化不改变指纹，不触发重排。
// =====================================================================

use std::sync::Mutex;

use super::{Tile, TileContent};

/// 网格固定 2 行。
pub const GRID_ROWS: usize = 2;

// =====================================================================
//  占位图 Occupancy
//  ---------------------------------------------------------------------
//  排版过程需要记录「哪些格子已被占用」。Occupancy 是一张按列组织的
//  二维 bool 数组：true 表示该格已被某个 cell 占用。
//
//  内存布局：Vec<[bool; 2]>，每个元素代表一列的上下两格。
//  作为全局静态变量复用：首次排版时按 required_capacity 分配，
//  后续 cell 增多时按需扩容，清空时只重置 bool 不重新分配。
// =====================================================================

/// 占位图：每列 GRID_ROWS 个 bool，true = 已被占用。全局复用，按需扩容。
struct Occupancy {
    cols: Vec<[bool; GRID_ROWS]>,
}

impl Occupancy {
    const fn new() -> Self {
        Self { cols: Vec::new() }
    }

    /// 确保容量 >= `capacity` 列。只在 cell 数量增长时扩容，不缩容。
    fn reset_with_capacity(&mut self, capacity: usize) {
        self.cols.fill([false; GRID_ROWS]);
        if self.cols.len() < capacity {
            self.cols.resize(capacity, [false; GRID_ROWS]);
        }
    }

    #[inline]
    fn is_free(&self, col: usize, row: usize) -> bool {
        !self.cols[col][row]
    }

    /// 为一个 cols×rows 的矩形寻找首个可放置位置，找到后立即占位并返回坐标。
    ///
    /// 扫描顺序：列优先——外层遍历列（从左到右），内层遍历行（从上到下）。
    fn occupy_rectangle(&mut self, cols: usize, rows: usize) -> (usize, usize) {
        for col in 0..self.cols.len() {
            let row_limit = GRID_ROWS - rows;
            for row in 0..=row_limit {
                if self.rect_free(col, row, cols, rows) {
                    self.mark_rect(col, row, cols, rows);
                    return (col, row);
                }
            }
        }
        panic!("逻辑错误：预分配空间绝对足够放置 {}×{} 矩形", cols, rows)
    }

    fn rect_free(&self, col: usize, row: usize, cols: usize, rows: usize) -> bool {
        for y in row..row + rows {
            for x in col..col + cols {
                if !self.is_free(x, y) {
                    return false;
                }
            }
        }
        true
    }

    fn mark_rect(&mut self, col: usize, row: usize, cols: usize, rows: usize) {
        for y in row..row + rows {
            for x in col..col + cols {
                self.cols[x][y] = true;
            }
        }
    }

    /// 返回被占用的列数：即最后一个有占用格的列的索引 + 1。
    fn used_column_count(&self) -> usize {
        for (idx, col) in self.cols.iter().enumerate() {
            if !col[0] && !col[1] {
                return idx;
            }
        }
        self.cols.len()
    }
}

// =====================================================================
//  公开 API
// =====================================================================

/// 一个 cell 在网格中的放置位置（纯网格坐标，无像素信息）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PlacedCell {
    pub col: usize,
    pub row: usize,
    /// 是否被 overlay 覆盖（true = 该 v1 cell 本帧不渲染，位置让给 overlay）。
    /// 仅 non-overlay tile 可能为 true；overlay tile 恒为 false。
    pub suppressed: bool,
}

/// 排版结果：每个 cell 的网格位置 + 总列数。
#[derive(Clone)]
pub struct Layout {
    /// 与输入 cells 同序，每个 cell 对应一个网格位置。
    pub placements: Vec<PlacedCell>,
    /// 实际占用的列数（用于窗口宽度计算）。
    pub total_cols: usize,
}

// =====================================================================
//  LayoutCache：全局排版缓存
//  ---------------------------------------------------------------------
//  Occupancy 全局复用（不每次 new），Layout 缓存按结构指纹命中。
//  指纹 = 每个 cell 的 (rows, cols, is_overlay) 序列，顺序敏感。
//  文本/数值变化不改变指纹 → 不触发重排。
// =====================================================================

struct LayoutCache {
    occupancy: Occupancy,
    /// 结构指纹：(rows, cols, is_overlay) 三元组序列
    fingerprint: Vec<(u8, u8, bool)>,
    cached: Option<Layout>,
}

impl LayoutCache {
    const fn new() -> Self {
        Self { occupancy: Occupancy::new(), fingerprint: Vec::new(), cached: None }
    }

    /// 判断 tiles 的结构指纹是否与缓存一致（命中则无需重排）。
    fn matches(&self, tiles: &[Tile]) -> bool {
        self.cached.is_some()
            && self.fingerprint.len() == tiles.len()
            && tiles
                .iter()
                .zip(self.fingerprint.iter())
                .all(|(c, &(rows, cols, is_overlay))| {
                    c.grid.rows == rows && c.grid.cols == cols && c.is_overlay == is_overlay
                })
    }
}

static CACHE: Mutex<LayoutCache> = Mutex::new(LayoutCache::new());

/// 排版函数：把 tiles 排入 2 行网格，返回每个 cell 的网格坐标 + 总列数。
///
/// 两阶段算法：
/// 1. 贪心排版所有 non-overlay tiles
/// 2. 对每个 overlay tile 找连续 v1 矩形覆盖；找不到则降级为普通 tile
pub fn layout(tiles: &[Tile]) -> Layout {
    let mut cache = CACHE.lock().unwrap();

    // ---- 缓存命中 ----
    if cache.matches(tiles) {
        return cache.cached.clone().unwrap();
    }

    // ---- 缓存未命中：两阶段排版 ----
    cache.occupancy.reset_with_capacity(tiles.len() * 3 + 2);

    // 结果数组：与 tiles 同序，先全部初始化为 (0,0,false)
    let mut placements: Vec<PlacedCell> = vec![PlacedCell { col: 0, row: 0, suppressed: false }; tiles.len()];

    // 阶段 1：贪心排版 non-overlay tiles，记录网格坐标
    for (i, tile) in tiles.iter().enumerate() {
        if tile.is_overlay {
            continue; // overlay 延后到阶段 2
        }
        let cols = tile.grid.cols as usize;
        let rows = tile.grid.rows as usize;
        let (col, row) = cache.occupancy.occupy_rectangle(cols, rows);
        placements[i] = PlacedCell { col, row, suppressed: false };
    }

    // 构建网格→tile 索引映射（阶段 2 查找用）
    // grid_map[(col, row)] = Some(tile_index) 表示该格被某个 non-overlay tile 占用
    let used_cols = cache.occupancy.cols.len();
    let mut grid_map: Vec<Vec<Option<usize>>> = vec![vec![None; GRID_ROWS]; used_cols];
    for (i, tile) in tiles.iter().enumerate() {
        if tile.is_overlay {
            continue;
        }
        let p = placements[i];
        for dc in 0..tile.grid.cols as usize {
            for dr in 0..tile.grid.rows as usize {
                grid_map[p.col + dc][p.row + dr] = Some(i);
            }
        }
    }

    // 阶段 2：为每个 overlay tile 找连续 v1 矩形覆盖
    for (i, tile) in tiles.iter().enumerate() {
        if !tile.is_overlay {
            continue;
        }
        let cols = tile.grid.cols as usize;
        let rows = tile.grid.rows as usize;

        match find_overlay_slot(&grid_map, &placements, tiles, cols, rows) {
            Some((col, row, suppressed_indices)) => {
                // 标记被覆盖的 v1 cell
                for idx in &suppressed_indices {
                    placements[*idx].suppressed = true;
                }
                // overlay 占用此位置（不标记 occupancy，因为它复用 v1 的空间）
                placements[i] = PlacedCell { col, row, suppressed: false };
                // 更新 grid_map：被覆盖的位置现在归属 overlay tile
                for dc in 0..cols {
                    for dr in 0..rows {
                        grid_map[col + dc][row + dr] = Some(i);
                    }
                }
            }
            None => {
                // 降级：找不到合适的 v1 矩形，走贪心扫描新起一列
                let (col, row) = cache.occupancy.occupy_rectangle(cols, rows);
                placements[i] = PlacedCell { col, row, suppressed: false };
            }
        }
    }

    let total_cols = cache.occupancy.used_column_count();
    let result = Layout { placements, total_cols };

    // ---- 更新缓存 ----
    cache.fingerprint.clear();
    cache
        .fingerprint
        .extend(tiles.iter().map(|c| (c.grid.rows, c.grid.cols, c.is_overlay)));
    cache.cached = Some(result.clone());

    result
}

/// 在已排好的网格中找一块 cols×rows 的连续矩形，要求矩形内所有 cell 都是 v1
/// 且未被覆盖（suppressed=false）。
///
/// 返回 (col, row, 被覆盖的 tile 索引列表)。
///
/// 扫描策略：列优先（与贪心排版一致），从左到右、从上到下找首个满足条件的矩形。
fn find_overlay_slot(
    grid_map: &[Vec<Option<usize>>],
    placements: &[PlacedCell],
    tiles: &[Tile],
    cols: usize,
    rows: usize,
) -> Option<(usize, usize, Vec<usize>)> {
    let col_limit = grid_map.len().saturating_sub(cols);
    let row_limit = GRID_ROWS - rows;

    for col in 0..=col_limit {
        for row in 0..=row_limit {
            let mut indices = Vec::with_capacity(cols * rows);
            let mut ok = true;

            for dc in 0..cols {
                for dr in 0..rows {
                    match grid_map.get(col + dc).and_then(|c| c.get(row + dr)).copied().flatten() {
                        Some(tile_idx) => {
                            // 必须是 v1 cell 且未被覆盖
                            let is_v1 = matches!(tiles[tile_idx].content, TileContent::V1Text { .. });
                            let not_suppressed = !placements[tile_idx].suppressed;
                            if is_v1 && not_suppressed {
                                indices.push(tile_idx);
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        None => {
                            // 空格不行——overlay 必须覆盖已有的 v1，不能占空位
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    break;
                }
            }

            if ok && indices.len() == cols * rows {
                return Some((col, row, indices));
            }
        }
    }
    None
}

/// 仅统计需要的列数（不计算网格坐标）。供窗口宽度计算用。
pub fn count_columns(tiles: &[Tile]) -> usize {
    layout(tiles).total_cols
}
