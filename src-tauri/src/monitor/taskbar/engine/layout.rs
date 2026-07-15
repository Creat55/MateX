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
//  排版算法
//  --------
//  贪心列优先扫描。对每个 cell，按「从左到右、每列内从上到下」的顺序
//  逐格试探，找首个能完整容纳该 cell 矩形的空闲位置，立即占位。
//
//  举例（2 行网格，放入 2×1 的 cell）：
//
//      列 0    列 1
//     ┌─────┬─────┐
//     │  A  │  ?  │  row 0   ← 已被 A 占用
//     ├─────┼─────┤
//     │  ?  │  ?  │  row 1   ← 空闲
//     └─────┴─────┘
//
//  2×1 需要一整列两行都空。列 0 的 row 1 虽空但 row 0 被占，放不下；
//  扫描到列 1，row 0 和 row 1 都空，占位成功。
//
//  占位图容量
//  ----------
//  Occupancy 在创建时按 `3 * cells.len() + 1` 预分配列数。每个 cell 最多
//  占 3 列，N 个 cell 最坏占 3N 列，预分配 3N+1 保证扫描必定命中空闲位。
//  因此无需懒扩展、无需 ensure_col、无需兜底分支。
//
//  缓存策略
//  --------
//  layout / count_columns 会在 window_proc 多处高频调用（WM_TIMER、
//  WM_HOST_COMMAND_WAKE、WM_DISPLAY_CHANGED 等），每次都重排太浪费。模块内部
//  维护一个全局 Occupancy + LayoutCache：
//    1. 结构指纹 = 每个 cell 的 (grid.rows, grid.cols) 序列。
//    2. 指纹匹配 → 直接返回缓存的 Layout（零计算）。
//    3. 指纹不匹配 → 清空 Occupancy → 重新贪心排版 → 更新缓存。
//  文本/数值变化不改变指纹，不触发重排。只有插件增删、grid 变化、
//  顺序调整才重排。
// =====================================================================

use std::sync::Mutex;

use super::Tile;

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
/// 2维数组，默认2行n列，全false
struct Occupancy {
    cols: Vec<[bool; GRID_ROWS]>,
}

impl Occupancy {
    /// 空的占位图（用于 const 初始化全局变量）。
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

    /// 查询 (col, row) 是否空闲。
    #[inline]
    fn is_free(&self, col: usize, row: usize) -> bool {
        !self.cols[col][row]
    }

    /// 为一个 cols×rows 的矩形寻找首个可放置位置，找到后立即占位并返回坐标。
    ///
    /// 扫描顺序：列优先——外层遍历列（从左到右），内层遍历行（从上到下）。
    /// row 上界：矩形高度为 rows，起点需满足 `row + rows <= GRID_ROWS`。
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

    /// 检查以 (col, row) 为左上角的 cols×rows 矩形是否全部空闲。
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

    /// 标记以 (col, row) 为左上角的 cols×rows 矩形为已占用。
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
                return idx; // 改为 idx
            }
        }
        self.cols.len() // 全部占满
    }
}

// =====================================================================
//  公开 API
//  ---------------------------------------------------------------------
//  layout：把 cells 排入网格，返回每个 cell 的网格坐标 + 总列数。
//  count_columns：仅统计列数（供窗口宽度计算用）。
// =====================================================================

/// 一个 cell 在网格中的放置位置（纯网格坐标，无像素信息）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PlacedCell {
    /// 左上角列索引
    pub col: usize,
    /// 左上角行索引
    pub row: usize,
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
//  指纹 = 每个 cell 的 (grid.rows, grid.cols) 序列，顺序敏感。
//  文本/数值变化不改变指纹 → 不触发重排。
// =====================================================================

struct LayoutCache {
    /// 全局复用的占位图，清空时只重置 bool 不重新分配。
    occupancy: Occupancy,
    /// 上次排版时的结构指纹，用于判断是否可以命中缓存。
    fingerprint: Vec<(u8, u8)>,
    /// 缓存的排版结果。
    cached: Option<Layout>,
    /// 缓存版本号：每次缓存失效（invalidate 或重新排版）时 +1。
    /// 外部可通过 version() 对比判断布局是否变化。
    version: u64,
}

impl LayoutCache {
    const fn new() -> Self {
        Self { occupancy: Occupancy::new(), fingerprint: Vec::new(), cached: None, version: 0 }
    }

    /// 判断 tiles 的结构指纹是否与缓存一致（命中则无需重排）。
    fn matches(&self, tiles: &[Tile]) -> bool {
        self.cached.is_some()
            && self.fingerprint.len() == tiles.len()
            && tiles.iter().zip(self.fingerprint.iter()).all(|(c, &(rows, cols))| c.grid.rows == rows && c.grid.cols == cols)
    }
}

static CACHE: Mutex<LayoutCache> = Mutex::new(LayoutCache::new());

/// 排版函数：把 tiles 排入 2 行网格，返回每个 cell 的网格坐标 + 总列数。
/// 纯逻辑，不涉及像素坐标。渲染层根据 (col, row) 自行计算像素位置。
/// 内部带结构指纹缓存：更新缓存或者直接取缓存： tiles 的 grid 布局不变时直接返回缓存结果，零计算。
pub fn layout(tiles: &[Tile]) -> Layout {
    let mut cache = CACHE.lock().unwrap();

    // ---- 缓存命中：结构指纹匹配，直接返回 ----
    if cache.matches(tiles) {
        return cache.cached.clone().unwrap();
    }

    // ---- 缓存未命中：清空 Occupancy → 重新贪心排版(允许扩容) ----
    cache.occupancy.reset_with_capacity(tiles.len() * 3);

    // 占位，并记录每个插件的起点坐标(x,y)
    let placements: Vec<PlacedCell> = tiles
        .iter()
        .map(|cell| {
            let cols = cell.grid.cols as usize;
            let rows = cell.grid.rows as usize;
            let (col, row) = cache.occupancy.occupy_rectangle(cols, rows);
            PlacedCell { col, row }
        })
        .collect();

    let total_cols = cache.occupancy.used_column_count();
    let result = Layout { placements, total_cols };

    // ---- 更新缓存 ----
    cache.fingerprint.clear();
    cache.fingerprint.extend(tiles.iter().map(|c| (c.grid.rows, c.grid.cols)));
    cache.cached = Some(result.clone());
    cache.version = cache.version.wrapping_add(1);

    result
}

/// 仅统计需要的列数（不计算网格坐标）。供窗口宽度计算用。
///
/// 与 [`layout`] tiles 结构不变时零计算。
pub fn count_columns(tiles: &[Tile]) -> usize {
    layout(tiles).total_cols
}

/// 使缓存失效。下次调 layout / count_columns 时强制重新排版。
/// 用于 metric 开关切换、插件增删等导致结构变化的场景。
pub fn invalidate() {
    let mut cache = CACHE.lock().unwrap();
    cache.cached = None;
    cache.fingerprint.clear();
    cache.version = cache.version.wrapping_add(1);
}

/// 当前缓存版本号。可用于外部判断布局是否自上次查询后发生变化。
pub fn version() -> u64 {
    CACHE.lock().unwrap().version
}
