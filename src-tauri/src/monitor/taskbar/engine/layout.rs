// =====================================================================
//  taskbar/engine/layout.rs
//  ---------------------------------------------------------------------
//  纯逻辑排版引擎：零图形依赖，可单测、可复用。
//
//  职责边界
//  --------
//  本模块负责「占位 + 分页」：
//    1. 把 tiles 排入 2 行 N 列网格，输出每个 tile 的网格坐标 (col, row)。
//    2. 按可用宽度按列分页（tile 可占 1–3 列，断点绝不切开跨列 tile）。
//    3. 同时给出窗口宽度（所有页的最大列宽 + 箭头槽宽），保证「宽度与内容同源」。
//  不涉及像素 y 坐标、DPI 缩放、rect 切分等渲染层关注的问题。
//
//  网格模型
//  --------
//  固定 2 行高，列数随 tile 数量动态增长。每个 Tile 携带 GridRequest
//  声明自己占多少行多少列，合法组合共 6 种：
//
//      1×1   1×2   1×3
//      2×1   2×2   2×3
//
//  v1 metric 隐式 1×1；v2 metric 由 PluginInfoV2.grid 声明（cols ≤ 2）；
//  v3 metric 由 PluginInfoV3.grid 声明（cols ≤ 3）。
//  tile 不可分割：必须一次性分配整个 rows×cols 的连续矩形。
//
//  两阶段排版算法（单页内）
//  ------------------------
//  阶段 1（贪心列优先扫描）：对所有 non-overlay tiles 按现有算法排版。
//  阶段 2（覆盖匹配）：对每个 overlay tile，在「当前页」已排好的网格中找一块
//    rows×cols 的连续矩形，要求矩形内所有 cell 都是 v1 且未被覆盖。
//    找到 → v1 cell 标记 suppressed，overlay 占位；
//    找不到 → overlay 保持隐藏（不降级成 Tile，避免新增列改变页宽）。
//
//  分页模型
//  --------
//  列距 pitch = cell_w + gap（物理像素，由调用方按 DPI 缩放后传入）。
//  无溢出容量：C_noarrow = floor((avail + gap) / pitch)
//  需要翻页时箭头槽 gutter 占两侧：C_arrow = floor((avail - 2*gutter + gap) / pitch)
//    C_arrow >= 1 → 用带箭头布局分页；
//    C_arrow == 0 但 C_noarrow >= 1 → 退化为无箭头布局（仍可分页，滚轮翻页可用），
//      绝不因为「箭头槽放不下」把整条监控条隐藏；
//    两者都为 0 → 无任何列可放，返回空布局（调用方隐藏窗口）。
//  分页按 tile 顺序贪心装箱：每加一个 tile 就重算该页列数，超过容量才另起一页。
//  因此跨列 tile 永远不会被页边界切断（页内排版永远整体分配）。
//
//  缓存策略
//  --------
//  指纹 = 每个 tile 的 (rows, cols, is_overlay, content_kind) 序列；
//  缓存键 = 指纹 + PagingParams（容量参数 + 页索引）。
//  文本/数值变化不改变指纹，不触发重排。
// =====================================================================

use std::sync::Mutex;

use super::{Tile, TileContent};

/// 网格固定 2 行。
pub const GRID_ROWS: usize = 2;

/// 翻页箭头槽宽（逻辑像素，调用方按 DPI 缩放后传入）。
pub const ARROW_GUTTER_LOGICAL: i32 = 16 + 4;

// =====================================================================
//  分页参数
// =====================================================================

/// 分页参数（全部为物理像素，由调用方按 DPI 缩放后传入）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PagingParams {
    /// 可用宽度（托盘/图标空段的宽度）。
    pub avail: i32,
    /// 单元格宽度。
    pub cell_w: i32,
    /// 单元格水平间距（列距 = cell_w + gap）。
    pub gap: i32,
    /// 翻页箭头槽宽（单侧）。无溢出时不生效。
    pub gutter: i32,
    /// 期望页索引（越界时自动夹到 [0, page_count-1]）。
    pub page_index: usize,
}

impl PagingParams {
    /// 无可用区信息时的兜底参数：不触发分页（按全部内容排单页）。
    pub fn unbounded() -> Self {
        Self { avail: i32::MAX / 4, cell_w: 96, gap: 4, gutter: 0, page_index: 0 }
    }
}

// =====================================================================
//  占位图 Occupancy
//  ---------------------------------------------------------------------
//  排版过程需要记录「哪些格子已被占用」。Occupancy 是一张按列组织的
//  二维 bool 数组：true 表示该格已被某个 tile 占用。
//
//  内存布局：Vec<[bool; 2]>，每个元素代表一列的上下两格。
//  作为全局静态变量复用：首次排版时按 required_capacity 分配，
//  后续 tile 增多时按需扩容，清空时只重置 bool 不重新分配。
// =====================================================================

/// 占位图：每列 GRID_ROWS 个 bool，true = 已被占用。全局复用，按需扩容。
struct Occupancy {
    cols: Vec<[bool; GRID_ROWS]>,
}

impl Occupancy {
    const fn new() -> Self {
        Self { cols: Vec::new() }
    }

    /// 确保容量 >= `capacity` 列。只在 tile 数量增长时扩容，不缩容。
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

/// 用独立 Occupancy 计算一组 non-overlay tiles 精确占用的列数（用于分页装箱）。
fn columns_of(tiles: &[Tile], indices: &[usize]) -> usize {
    let mut occ = Occupancy::new();
    occ.reset_with_capacity(indices.len() * 3 + 2);
    for &i in indices {
        let tile = &tiles[i];
        if tile.is_overlay {
            continue;
        }
        occ.occupy_rectangle(tile.grid.cols as usize, tile.grid.rows as usize);
    }
    occ.used_column_count()
}

// =====================================================================
//  公开 API
// =====================================================================

/// 一个 tile 在网格中的放置位置（纯网格坐标，无像素信息）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PlacedCell {
    pub col: usize,
    pub row: usize,
    /// 是否被 overlay 覆盖（true = 该 v1 tile 本帧不渲染，位置让给 overlay）。
    /// 仅 non-overlay tile 可能为 true；overlay tile 恒为 false。
    pub suppressed: bool,
}

/// 排版结果：当前页每个 tile 的网格位置 + 分页信息 + 窗口宽度。
#[derive(Clone)]
pub struct Layout {
    /// 与输入 tiles 同序，每个 tile 对应一个网格位置（隐藏 tile 的坐标无意义）。
    pub placements: Vec<PlacedCell>,
    /// 当前页实际占用的列数。
    pub page_cols: usize,
    /// 所有页中最大的列数（决定窗口宽度）。
    pub max_page_cols: usize,
    /// 当前页索引（已夹到 [0, page_count-1]）。
    pub page_index: usize,
    /// 总页数。0 表示无内容（窗口应隐藏）。
    pub page_count: usize,
    /// 是否存在溢出（需要翻页）。true → 窗口两侧有箭头槽。
    pub overflow: bool,
    /// 本页不参与渲染的 tile 索引。
    pub hidden_tiles: Vec<usize>,
    /// 本页参与渲染的 tile 索引（升序）。
    pub visible_tile_indices: Vec<usize>,
    /// 窗口宽度（物理像素）。宽度唯一来源：所有页最大列宽 + 箭头槽宽。
    pub window_width: i32,
    /// 箭头槽宽（物理像素）。0 = 无溢出；>0 时内容整体右移一个槽宽。
    pub gutter: i32,
}

impl Layout {
    /// 空布局（无内容，窗口应隐藏）。
    fn empty(tiles_len: usize, overflow: bool) -> Self {
        Self {
            placements: vec![PlacedCell { col: 0, row: 0, suppressed: false }; tiles_len],
            page_cols: 0,
            max_page_cols: 0,
            page_index: 0,
            page_count: 0,
            overflow,
            hidden_tiles: (0..tiles_len).collect(),
            visible_tile_indices: Vec::new(),
            window_width: 0,
            gutter: 0,
        }
    }
}

// =====================================================================
//  LayoutCache：全局排版缓存
// =====================================================================

struct LayoutCache {
    occupancy: Occupancy,
    /// 结构指纹：(rows, cols, is_overlay, content_kind) 序列
    fingerprint: Vec<(u8, u8, bool, u8)>,
    /// 上次排版使用的分页参数（容量 + 页索引）。
    params: Option<PagingParams>,
    cached: Option<Layout>,
}

impl LayoutCache {
    const fn new() -> Self {
        Self { occupancy: Occupancy::new(), fingerprint: Vec::new(), params: None, cached: None }
    }

    /// 判断 tiles 结构指纹 + 分页参数是否与缓存一致（命中则无需重排）。
    fn matches(&self, tiles: &[Tile], params: &PagingParams) -> bool {
        self.cached.is_some()
            && self.params == Some(*params)
            && self.fingerprint.len() == tiles.len()
            && tiles
                .iter()
                .zip(self.fingerprint.iter())
                .all(|(c, &(rows, cols, is_overlay, kind))| {
                    c.grid.rows == rows
                        && c.grid.cols == cols
                        && c.is_overlay == is_overlay
                        && content_kind(c) == kind
                })
    }
}

/// tile 内容类型（overlay 只覆盖 v1，缓存指纹必须包含它）。
fn content_kind(tile: &Tile) -> u8 {
    match &tile.content {
        TileContent::V1Text { .. } => 0,
        TileContent::V2Text { .. } => 1,
        TileContent::V3Custom { .. } => 2,
    }
}

static CACHE: Mutex<LayoutCache> = Mutex::new(LayoutCache::new());

/// 排版函数：把 tiles 排入 2 行网格并按可用宽度分页。
///
/// 一次调用同时决定：
///   1. 当前页的网格坐标（渲染内容）
///   2. 窗口宽度（所有页最大列宽 + 箭头槽宽）
/// 调用方必须用同一个返回值做窗口宽度和渲染，避免「宽度按旧页、内容按新页」的错位帧。
pub fn layout(tiles: &[Tile], params: &PagingParams) -> Layout {
    let mut cache = CACHE.lock().unwrap();

    // ---- 缓存命中 ----
    if cache.matches(tiles, params) {
        return cache.cached.clone().unwrap();
    }

    // ---- 容量计算 ----
    let pitch = (params.cell_w + params.gap).max(1);
    let no_arrow_capacity = ((params.avail + params.gap).max(0) / pitch) as usize;
    let non_overlay_indices: Vec<usize> = tiles
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.is_overlay)
        .map(|(i, _)| i)
        .collect();
    let full_cols = if non_overlay_indices.is_empty() { 0 } else { columns_of(tiles, &non_overlay_indices) };
    let overflow = full_cols > no_arrow_capacity;
    // 需要翻页时两侧要留箭头槽，重新算能放几列。
    let arrow_capacity = ((params.avail - 2 * params.gutter + params.gap).max(0) / pitch) as usize;
    // ★ 「能放 1 列就必须显示」：箭头槽放不下（arrow_capacity == 0）但去掉箭头槽
    // 仍能放至少 1 列时，退化为无箭头布局继续分页（滚轮翻页仍可用），
    // 而不是把整条监控条隐藏。
    let arrow_slot = overflow && arrow_capacity >= 1;
    let capacity = if overflow {
        if arrow_capacity == 0 { no_arrow_capacity } else { arrow_capacity }
    } else {
        no_arrow_capacity
    };
    let eff_gutter = if arrow_slot { params.gutter } else { 0 };

    if overflow && capacity == 0 {
        eprintln!(
            "[layout] 可用宽度不足以容纳任何列（avail={} cell_w={} gutter={}），隐藏监控窗口",
            params.avail, params.cell_w, params.gutter
        );
        let result = Layout::empty(tiles.len(), true);
        update_cache(&mut cache, tiles, params, &result);
        return result;
    }

    // ---- 按列分页：贪心装箱，断点绝不切开跨列 tile ----
    let pages = paginate(tiles, &non_overlay_indices, capacity);
    let page_count = pages.len();
    let page_index = if page_count == 0 { 0 } else { params.page_index.min(page_count - 1) };

    let page_cols_vec: Vec<usize> = pages.iter().map(|p| columns_of(tiles, p)).collect();
    let max_page_cols = page_cols_vec.iter().copied().max().unwrap_or(0);

    // ---- 窗口宽度：所有页最大列宽 + 箭头槽宽（翻页不改变宽度）----
    let grid_w = if max_page_cols > 0 {
        max_page_cols as i32 * params.cell_w + (max_page_cols as i32 - 1) * params.gap
    } else {
        0
    };
    let window_width = if arrow_slot && max_page_cols > 0 {
        grid_w + 2 * eff_gutter
    } else {
        grid_w
    };

    if page_count == 0 {
        let result = Layout {
            window_width,
            overflow,
            ..Layout::empty(tiles.len(), overflow)
        };
        update_cache(&mut cache, tiles, params, &result);
        return result;
    }

    // ---- 当前页排版 ----
    cache.occupancy.reset_with_capacity(tiles.len() * 3 + 2);
    let mut placements: Vec<PlacedCell> = vec![PlacedCell { col: 0, row: 0, suppressed: false }; tiles.len()];

    let page = &pages[page_index];
    for &i in page {
        let tile = &tiles[i];
        let (col, row) = cache.occupancy.occupy_rectangle(tile.grid.cols as usize, tile.grid.rows as usize);
        placements[i] = PlacedCell { col, row, suppressed: false };
    }

    // 网格 → tile 索引映射（overlay 查找用）
    let used_cols = cache.occupancy.cols.len();
    let mut grid_map: Vec<Vec<Option<usize>>> = vec![vec![None; GRID_ROWS]; used_cols];
    for &i in page {
        let p = placements[i];
        for dc in 0..tiles[i].grid.cols as usize {
            for dr in 0..tiles[i].grid.rows as usize {
                grid_map[p.col + dc][p.row + dr] = Some(i);
            }
        }
    }

    let mut visible_tile_indices: Vec<usize> = Vec::with_capacity(page.len() + tiles.len());
    // 阶段 2：overlay 只在当前页的 v1 矩形里找位置；找不到保持隐藏（不降级成 Tile）。
    for (i, tile) in tiles.iter().enumerate() {
        if !tile.is_overlay {
            continue;
        }
        let cols = tile.grid.cols as usize;
        let rows = tile.grid.rows as usize;
        if let Some((col, row, suppressed_indices)) =
            find_overlay_slot(&grid_map, &placements, tiles, cols, rows)
        {
            for idx in &suppressed_indices {
                placements[*idx].suppressed = true;
            }
            placements[i] = PlacedCell { col, row, suppressed: false };
            for dc in 0..cols {
                for dr in 0..rows {
                    grid_map[col + dc][row + dr] = Some(i);
                }
            }
            visible_tile_indices.push(i);
        }
    }
    for &i in page {
        if !placements[i].suppressed {
            visible_tile_indices.push(i);
        }
    }
    visible_tile_indices.sort_unstable();
    visible_tile_indices.dedup();

    let visible_set: Vec<bool> = {
        let mut set = vec![false; tiles.len()];
        for &i in &visible_tile_indices {
            set[i] = true;
        }
        set
    };
    let hidden_tiles: Vec<usize> = (0..tiles.len()).filter(|&i| !visible_set[i]).collect();

    let result = Layout {
        placements,
        page_cols: page_cols_vec[page_index],
        max_page_cols,
        page_index,
        page_count,
        overflow,
        hidden_tiles,
        visible_tile_indices,
        window_width,
        gutter: eff_gutter,
    };

    // ---- 更新缓存 ----
    update_cache(&mut cache, tiles, params, &result);

    result
}

/// 贪心按列分页。返回每页的 tile 索引列表（只含 non-overlay tiles）。
///
/// 每加入一个 tile 就重算该页精确列数（tile 可共享列的第二行），
/// 超过容量则把该 tile 移到新页，保证页宽 <= capacity（单 tile 超容量时独占一页）。
fn paginate(tiles: &[Tile], non_overlay_indices: &[usize], capacity: usize) -> Vec<Vec<usize>> {
    if capacity == 0 {
        return Vec::new();
    }
    let mut pages: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    for &i in non_overlay_indices {
        if current.is_empty() {
            current.push(i);
            continue;
        }
        current.push(i);
        if columns_of(tiles, &current) > capacity {
            current.pop();
            pages.push(std::mem::take(&mut current));
            current.push(i);
        }
    }
    if !current.is_empty() {
        pages.push(current);
    }
    pages
}

fn update_cache(cache: &mut LayoutCache, tiles: &[Tile], params: &PagingParams, result: &Layout) {
    cache.fingerprint.clear();
    cache
        .fingerprint
        .extend(tiles.iter().map(|c| (c.grid.rows, c.grid.cols, c.is_overlay, content_kind(c))));
    cache.params = Some(*params);
    cache.cached = Some(result.clone());
}

/// 在已排好的网格中找一块 cols×rows 的连续矩形，要求矩形内所有 cell 都是 v1
/// 且未被覆盖（suppressed=false）。
///
/// 返回 (col, row, 被覆盖的 tile 索引列表)。
fn find_overlay_slot(
    grid_map: &[Vec<Option<usize>>],
    placements: &[PlacedCell],
    tiles: &[Tile],
    cols: usize,
    rows: usize,
) -> Option<(usize, usize, Vec<usize>)> {
    let col_limit = grid_map.len().checked_sub(cols)?;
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

// =====================================================================
//  单元测试
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use monitor_plugin_abi::GridRequest;

    fn params(avail: i32, gutter: i32, page_index: usize) -> PagingParams {
        PagingParams { avail, cell_w: 96, gap: 4, gutter, page_index }
    }

    fn v1s(n: usize) -> Vec<Tile> {
        (0..n).map(|i| Tile::v1(format!("l{i}"), 0.0, 0, "", 0)).collect()
    }

    /// 跨列 tile 永远不被页边界切断：含 1×3 tile 时每页列数要么整体容纳，要么独占一页。
    #[test]
    fn multi_column_tile_not_split() {
        let mut tiles = vec![
            Tile::v2(vec!["a".into(), "b".into(), "c".into()], GridRequest::CELL_1X3, crate::monitor::taskbar::engine::Align::Right, 0),
        ];
        tiles.extend(v1s(10));
        let total = layout(&tiles, &params(196, 20, 0));
        assert!(total.overflow);
        assert!(total.page_count > 1);
        assert!(total.visible_tile_indices.contains(&0));
        // 第 0 页包含 1×3 tile → 该页列数必然 >= 3
        assert!(total.page_cols >= 3);
        // 每页非空，且所有 non-overlay tile 都出现在某一页
    }

    /// 容量为 1 时分页不允许挤进第二列。
    #[test]
    fn capacity_one_paginates() {
        let tiles = v1s(6);
        let l = layout(&tiles, &params(140, 20, 0));
        assert!(l.overflow);
        assert_eq!(l.page_cols, 1);
        assert_eq!(l.page_count, 3); // 每页 2 行 = 2 个 1×1 tile
        assert_eq!(l.visible_tile_indices, vec![0, 1]);
        assert_eq!(l.window_width, 96 + 2 * 20);
    }

    /// 箭头槽放不下但「无箭头仍能放 1 列」时：退化为无箭头布局继续分页，
    /// 不允许把整条监控条隐藏（回归：图标簇紧邻 Start 时被误判为 0 列）。
    #[test]
    fn capacity_one_without_arrow_slot_still_paginates() {
        let tiles = v1s(6);
        // avail=120：无箭头容量 = (120+4)/100 = 1；带箭头容量 = (120-40+4)/100 = 0。
        let l = layout(&tiles, &params(120, 20, 0));
        assert!(l.overflow);
        assert_eq!(l.page_cols, 1);
        assert_eq!(l.page_count, 3);
        assert_eq!(l.visible_tile_indices, vec![0, 1]);
        assert_eq!(l.window_width, 96); // 无箭头槽
        assert_eq!(l.gutter, 0);
    }

    /// 容量 < 1 时无页可排，窗口宽度为 0（调用方隐藏窗口）。
    #[test]
    fn capacity_below_one_hides() {
        let tiles = v1s(2);
        let l = layout(&tiles, &params(40, 20, 0));
        assert!(l.overflow);
        assert_eq!(l.page_count, 0);
        assert_eq!(l.page_cols, 0);
        assert_eq!(l.window_width, 0);
        assert_eq!(l.hidden_tiles, vec![0, 1]);
        assert!(l.visible_tile_indices.is_empty());
    }

    /// 空列表：没有页、宽度 0。
    #[test]
    fn empty_list() {
        let l = layout(&[], &params(500, 20, 0));
        assert_eq!(l.page_count, 0);
        assert_eq!(l.window_width, 0);
        assert!(l.visible_tile_indices.is_empty());
        assert!(l.hidden_tiles.is_empty());
    }

    /// 末页不满：页列数按实际占用，不虚占空列；宽度取所有页最大值。
    #[test]
    fn last_page_partial_and_width_is_max() {
        let tiles = v1s(4); // 4 个 1×1 = 2 列，无溢出
        let l0 = layout(&tiles, &params(196, 20, 0));
        assert!(!l0.overflow);
        assert_eq!(l0.page_count, 1);
        assert_eq!(l0.page_cols, 2);
        assert_eq!(l0.window_width, 2 * 96 + 4);

        // 5 个 tile：容量 2 列、需要翻页（箭头槽占宽）
        let tiles = v1s(5);
        let narrow = PagingParams { avail: 236, cell_w: 96, gap: 4, gutter: 20, page_index: 0 };
        // C_arrow = floor((236 - 40 + 4)/100) = 2
        let l = layout(&tiles, &narrow);
        assert!(l.overflow);
        assert_eq!(l.page_count, 2);
        assert_eq!(l.page_cols, 2);
        assert_eq!(l.window_width, 2 * 96 + 4 + 40);
        // 末页 1 个 tile
        let last = layout(&tiles, &PagingParams { page_index: 1, ..narrow });
        assert_eq!(last.page_index, 1);
        assert_eq!(last.page_cols, 1);
        assert_eq!(last.window_width, l.window_width); // 翻页不改变宽度
        assert_eq!(last.visible_tile_indices, vec![4]);
    }

    /// 页索引越界自动夹紧。
    #[test]
    fn page_index_clamped() {
        let tiles = v1s(6);
        let l = layout(&tiles, &PagingParams { avail: 140, gutter: 20, page_index: 99, cell_w: 96, gap: 4 });
        assert_eq!(l.page_count, 3);
        assert_eq!(l.page_index, 2);
    }

    /// overlay 只在当前页找 v1：找不到时保持隐藏，不新增列。
    #[test]
    fn overlay_hidden_when_no_v1_on_page() {
        use monitor_plugin_abi::v3::{HostTarget, PluginRenderFn};

        unsafe extern "C" fn dummy_render(_: *const HostTarget, _: *const f32, _: f32) {}
        let render: PluginRenderFn = dummy_render;

        let mut tiles = Vec::new();
        // 前两个是 v2（第 0 页），v1 都在第 1 页；overlay 在页 0 找不到 v1。
        tiles.push(Tile::v2(vec!["x".into()], GridRequest::CELL_1X1, crate::monitor::taskbar::engine::Align::Right, 0));
        tiles.push(Tile::v2(vec!["y".into()], GridRequest::CELL_1X1, crate::monitor::taskbar::engine::Align::Right, 0));
        tiles.push(Tile::v1("a", 0.0, 0, "", 0));
        tiles.push(Tile::v1("b", 0.0, 0, "", 0));
        tiles.push(Tile::v3(render, GridRequest::CELL_1X1, "p", true));

        let p = PagingParams { avail: 140, gutter: 20, cell_w: 96, gap: 4, page_index: 0 };
        let l = layout(&tiles, &p);
        assert!(l.overflow);
        assert_eq!(l.page_cols, 1);
        assert!(l.hidden_tiles.contains(&4), "第 0 页只有 v2，overlay 必须隐藏");
        assert_eq!(l.page_count, 2);
    }
}
