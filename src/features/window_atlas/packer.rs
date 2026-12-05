//! 64px 对齐的 2D Shelf 图集排布器，支持多窗口等比缩放、紧贴画布与防抖复用。
use crate::protocol::window_atlas::{ATLAS_ALIGN, ATLAS_PADDING, AtlasSlot, WindowKind};

/// 单个图集硬件编码画布的最大允许物理分辨率（4K UHD）。
const MAX_ATLAS_W: u32 = 3840;
const MAX_ATLAS_H: u32 = 2160;
const MIN_ATLAS_W: u32 = 640;
const MIN_ATLAS_H: u32 = 480;
const MENU_HEADROOM: u32 = 384;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WindowCaptureSpec {
    pub window_id: u64,
    pub parent_window_id: u64,
    pub pid: u32,
    pub kind: WindowKind,
    pub app_name: String,
    pub title: String,
    /// 待捕获的可见物理像素尺寸。
    pub physical_width: u32,
    pub physical_height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub min_logical_width: u32,
    pub min_logical_height: u32,
    pub max_logical_width: u32,
    pub max_logical_height: u32,
    pub dpi_scale: f32,
    pub rel_x: i32,
    pub rel_y: i32,
    pub corner_radius: u16,
    pub icon_png_b64: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PackResult {
    pub atlas_width: u32,
    pub atlas_height: u32,
    pub slots: Vec<AtlasSlot>,
    /// true 表示槽位位置或画布大小发生了变化，调用方需清空画布并重绘全部槽位。
    pub relayout: bool,
    /// 若超出最大画布，记录被截断的窗口数量。
    pub truncated: usize,
}

const fn align_up(value: u32, align: u32) -> u32 {
    if value == 0 {
        return align;
    }
    let rem = value % align;
    if rem == 0 { value } else { value + (align - rem) }
}

fn tight_canvas_size(slots: &[AtlasSlot]) -> (u32, u32) {
    let used_w = slots
        .iter()
        .map(|s| s.atlas_x + s.atlas_w)
        .max()
        .unwrap_or(MIN_ATLAS_W);
    let used_h = slots
        .iter()
        .map(|s| s.atlas_y + s.atlas_h)
        .max()
        .unwrap_or(MIN_ATLAS_H);
    (
        align_up(used_w, ATLAS_ALIGN).clamp(MIN_ATLAS_W, MAX_ATLAS_W) & !1,
        align_up(used_h, ATLAS_ALIGN).clamp(MIN_ATLAS_H, MAX_ATLAS_H) & !1,
    )
}

/// 首次全量排布时适度保留右/下侧对齐余量，使后续右键菜单可直接就地放入而不必重建编码画布。
fn tight_canvas_size_with_headroom(slots: &[AtlasSlot]) -> (u32, u32) {
    let (base_w, base_h) = tight_canvas_size(slots);
    let w = if base_w < 1920 {
        align_up(base_w.saturating_add(MENU_HEADROOM), ATLAS_ALIGN).min(1920)
    } else if base_w > 1920 && base_w + MENU_HEADROOM <= MAX_ATLAS_W {
        align_up(base_w.saturating_add(MENU_HEADROOM), ATLAS_ALIGN).min(MAX_ATLAS_W)
    } else {
        base_w
    };
    let h = if base_h < 1088 {
        align_up(base_h.saturating_add(MENU_HEADROOM), ATLAS_ALIGN).min(1088)
    } else if base_h > 1088 && base_h + MENU_HEADROOM <= MAX_ATLAS_H {
        align_up(base_h.saturating_add(MENU_HEADROOM), ATLAS_ALIGN).min(MAX_ATLAS_H)
    } else {
        base_h
    };
    (w & !1, h & !1)
}

fn slot_overlaps(ax: u32, ay: u32, aw: u32, ah: u32, b: &AtlasSlot) -> bool {
    let ox = ax < b.atlas_x + b.atlas_w + ATLAS_PADDING
        && b.atlas_x < ax + aw + ATLAS_PADDING;
    let oy = ay < b.atlas_y + b.atlas_h + ATLAS_PADDING
        && b.atlas_y < ay + ah + ATLAS_PADDING;
    ox && oy
}

fn find_free_aligned_spot(
    placed: &[AtlasSlot],
    need_w: u32,
    need_h: u32,
    canvas_w: u32,
    canvas_h: u32,
) -> Option<(u32, u32)> {
    if need_w > canvas_w || need_h > canvas_h {
        return None;
    }
    let mut xs = vec![0u32];
    let mut ys = vec![0u32];
    for s in placed {
        let nx = align_up(s.atlas_x + s.atlas_w + ATLAS_PADDING, ATLAS_ALIGN);
        let ny = align_up(s.atlas_y + s.atlas_h + ATLAS_PADDING, ATLAS_ALIGN);
        if nx + need_w <= canvas_w {
            xs.push(nx);
        }
        if ny + need_h <= canvas_h {
            ys.push(ny);
        }
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();

    for &y in &ys {
        if y + need_h > canvas_h {
            continue;
        }
        for &x in &xs {
            if x + need_w > canvas_w {
                continue;
            }
            if !placed.iter().any(|b| slot_overlaps(x, y, need_w, need_h, b)) {
                return Some((x, y));
            }
        }
    }
    None
}

/// 在现有画布内尽量原地保留已有窗口坐标，并将新弹出的菜单/浮层放入空闲对齐区域，同时严格保持输入 Z-order，消除多级子菜单覆盖错乱。
fn try_reuse_layout(
    windows: &[WindowCaptureSpec],
    existing: &[AtlasSlot],
    canvas_w: u32,
    canvas_h: u32,
) -> Option<Vec<AtlasSlot>> {
    if existing.is_empty() || windows.is_empty() {
        return None;
    }
    let single_existing = existing.len() == 1 && windows.len() == 1;
    let mut placed_with_order: Vec<(usize, AtlasSlot)> = Vec::with_capacity(windows.len());
    let mut pending_new: Vec<(usize, &WindowCaptureSpec)> = Vec::new();

    for (idx, win) in windows.iter().enumerate() {
        let Some(prev) = existing.iter().find(|s| s.window_id == win.window_id) else {
            pending_new.push((idx, win));
            continue;
        };
        let prev_cell_w = align_up(prev.atlas_w.saturating_add(ATLAS_PADDING), ATLAS_ALIGN);
        let prev_cell_h = align_up(prev.atlas_h.saturating_add(ATLAS_PADDING), ATLAS_ALIGN);
        let need_w = win.physical_width.max(2);
        let need_h = win.physical_height.max(2);
        if !single_existing
            && (need_w + ATLAS_PADDING > prev_cell_w || need_h + ATLAS_PADDING > prev_cell_h)
        {
            return None;
        }
        if prev.atlas_x + need_w > canvas_w || prev.atlas_y + need_h > canvas_h {
            return None;
        }
        if win.kind == WindowKind::Main {
            if need_w * 2 < prev.atlas_w && prev.atlas_w > 256 {
                return None;
            }
            if need_h * 2 < prev.atlas_h && prev.atlas_h > 256 {
                return None;
            }
        }
        let slot = AtlasSlot {
            window_id: win.window_id,
            parent_window_id: win.parent_window_id,
            pid: win.pid,
            kind: win.kind,
            app_name: win.app_name.clone(),
            title: win.title.clone(),
            atlas_x: prev.atlas_x,
            atlas_y: prev.atlas_y,
            atlas_w: need_w,
            atlas_h: need_h,
            logical_width: win.logical_width.max(1),
            logical_height: win.logical_height.max(1),
            min_logical_width: win.min_logical_width.max(1),
            min_logical_height: win.min_logical_height.max(1),
            max_logical_width: win.max_logical_width,
            max_logical_height: win.max_logical_height,
            dpi_scale: win.dpi_scale.max(0.5),
            rel_x: win.rel_x,
            rel_y: win.rel_y,
            corner_radius: win.corner_radius,
            icon_png_b64: win.icon_png_b64.clone(),
        };
        if placed_with_order.iter().any(|(_, b)| {
            slot_overlaps(slot.atlas_x, slot.atlas_y, slot.atlas_w, slot.atlas_h, b)
        }) {
            return None;
        }
        placed_with_order.push((idx, slot));
    }

    if placed_with_order.is_empty() {
        return None;
    }

    let mut placed_refs: Vec<AtlasSlot> =
        placed_with_order.iter().map(|(_, s)| s.clone()).collect();
    for (idx, win) in pending_new {
        let need_w = win.physical_width.clamp(2, MAX_ATLAS_W);
        let need_h = win.physical_height.clamp(2, MAX_ATLAS_H);
        let (x, y) = find_free_aligned_spot(&placed_refs, need_w, need_h, canvas_w, canvas_h)?;
        let slot = AtlasSlot {
            window_id: win.window_id,
            parent_window_id: win.parent_window_id,
            pid: win.pid,
            kind: win.kind,
            app_name: win.app_name.clone(),
            title: win.title.clone(),
            atlas_x: x,
            atlas_y: y,
            atlas_w: need_w,
            atlas_h: need_h,
            logical_width: win.logical_width.max(1),
            logical_height: win.logical_height.max(1),
            min_logical_width: win.min_logical_width.max(1),
            min_logical_height: win.min_logical_height.max(1),
            max_logical_width: win.max_logical_width,
            max_logical_height: win.max_logical_height,
            dpi_scale: win.dpi_scale.max(0.5),
            rel_x: win.rel_x,
            rel_y: win.rel_y,
            corner_radius: win.corner_radius,
            icon_png_b64: win.icon_png_b64.clone(),
        };
        placed_refs.push(slot.clone());
        placed_with_order.push((idx, slot));
    }

    placed_with_order.sort_by_key(|(idx, _)| *idx);
    let reused: Vec<AtlasSlot> = placed_with_order.into_iter().map(|(_, s)| s).collect();

    // 仅当全部是主窗口且既无弹窗离开也无弹窗进入、而画布显著过大时才收缩，避免关闭右键菜单导致主窗重排抽搐。
    let all_main_only = windows.iter().all(|w| w.kind == WindowKind::Main)
        && existing.iter().all(|s| s.kind == WindowKind::Main);
    if all_main_only {
        let (tight_w, tight_h) = tight_canvas_size(&reused);
        if canvas_w > tight_w.saturating_mul(2) || canvas_h > tight_h.saturating_mul(2) {
            return None;
        }
    }
    Some(reused)
}

fn pack_with_scale(
    windows: &[WindowCaptureSpec],
    scale: f32,
    max_w: u32,
    max_h: u32,
    allow_crop: bool,
) -> (Vec<AtlasSlot>, usize) {
    // 按高度降序排列以提高 Shelf 填充率，排完后还原输入顺序以维持 Z-order。
    let mut order: Vec<usize> = (0..windows.len()).collect();
    order.sort_by(|&a, &b| {
        windows[b]
            .physical_height
            .cmp(&windows[a].physical_height)
            .then_with(|| a.cmp(&b))
    });

    let mut cursor_x = 0u32;
    let mut cursor_y = 0u32;
    let mut row_h = 0u32;
    let mut placed_with_order: Vec<(usize, AtlasSlot)> = Vec::with_capacity(windows.len());
    let mut truncated = 0usize;

    for idx in order {
        let win = &windows[idx];
        let (mut draw_w, mut draw_h) = if scale >= 0.999 {
            (win.physical_width.max(2), win.physical_height.max(2))
        } else {
            let (min_w, min_h) = if win.kind == WindowKind::Main {
                (64, 48)
            } else {
                (32, 24)
            };
            (
                (((win.physical_width as f32 * scale).round() as u32) & !1).max(min_w),
                (((win.physical_height as f32 * scale).round() as u32) & !1).max(min_h),
            )
        };
        if !allow_crop {
            if draw_w > max_w || draw_h > max_h {
                truncated += 1;
                continue;
            }
        } else {
            // 仅在最小缩比依然放不下的极端情况封顶裁剪，避免彻底无法展示。
            draw_w = draw_w.min(max_w).max(2);
            draw_h = draw_h.min(max_h).max(2);
        }

        if cursor_x > 0 && cursor_x + draw_w > max_w {
            cursor_x = 0;
            cursor_y = cursor_y.saturating_add(row_h);
            row_h = 0;
        }
        if cursor_x + draw_w > max_w || cursor_y + draw_h > max_h {
            truncated += 1;
            continue;
        }

        placed_with_order.push((
            idx,
            AtlasSlot {
                window_id: win.window_id,
                parent_window_id: win.parent_window_id,
                pid: win.pid,
                kind: win.kind,
                app_name: win.app_name.clone(),
                title: win.title.clone(),
                atlas_x: cursor_x,
                atlas_y: cursor_y,
                atlas_w: draw_w,
                atlas_h: draw_h,
                logical_width: win.logical_width.max(1),
                logical_height: win.logical_height.max(1),
                min_logical_width: win.min_logical_width.max(1),
                min_logical_height: win.min_logical_height.max(1),
                max_logical_width: win.max_logical_width,
                max_logical_height: win.max_logical_height,
                dpi_scale: win.dpi_scale.max(0.5),
                rel_x: win.rel_x,
                rel_y: win.rel_y,
                corner_radius: win.corner_radius,
                icon_png_b64: win.icon_png_b64.clone(),
            },
        ));

        // 下一槽位起点按 padding + 64px 对齐推进，隔离编码宏块与线性采样边界。
        let step_w = align_up(draw_w.saturating_add(ATLAS_PADDING), ATLAS_ALIGN);
        let step_h = align_up(draw_h.saturating_add(ATLAS_PADDING), ATLAS_ALIGN);
        cursor_x = cursor_x.saturating_add(step_w);
        row_h = row_h.max(step_h);
    }

    placed_with_order.sort_by_key(|(idx, _)| *idx);
    let slots = placed_with_order.into_iter().map(|(_, s)| s).collect();
    (slots, truncated)
}

pub(crate) fn pack_slots(
    windows: &[WindowCaptureSpec],
    existing: &[AtlasSlot],
    existing_canvas: (u32, u32),
) -> PackResult {
    if windows.is_empty() {
        return PackResult {
            atlas_width: MIN_ATLAS_W,
            atlas_height: MIN_ATLAS_H,
            slots: Vec::new(),
            relayout: !existing.is_empty(),
            truncated: 0,
        };
    }

    if existing_canvas.0 >= MIN_ATLAS_W
        && existing_canvas.1 >= MIN_ATLAS_H
        && let Some(reused) = try_reuse_layout(windows, existing, existing_canvas.0, existing_canvas.1)
    {
        return PackResult {
            atlas_width: existing_canvas.0,
            atlas_height: existing_canvas.1,
            slots: reused,
            relayout: false,
            truncated: 0,
        };
    }

    // 优先 1:1 排布；若多窗口总面积超过 4K 画布，则在 [0.15, 1.0] 统一等比缩小至所有窗口全部装下。
    let (mut slots, mut truncated) = pack_with_scale(windows, 1.0, MAX_ATLAS_W, MAX_ATLAS_H, false);
    if truncated > 0 {
        let mut lo = 0.15f32;
        let mut hi = 1.0f32;
        let mut best: Option<Vec<AtlasSlot>> = None;
        for _ in 0..12 {
            let mid = (lo + hi) * 0.5;
            let (cand, cand_trunc) = pack_with_scale(windows, mid, MAX_ATLAS_W, MAX_ATLAS_H, false);
            if cand_trunc == 0 && cand.len() == windows.len() {
                best = Some(cand);
                lo = mid;
            } else {
                hi = mid;
            }
        }
        if let Some(fitted) = best {
            slots = fitted;
            truncated = 0;
        } else {
            let (fallback, fb_trunc) =
                pack_with_scale(windows, 0.15, MAX_ATLAS_W, MAX_ATLAS_H, true);
            slots = fallback;
            truncated = fb_trunc;
        }
    }

    let (atlas_width, atlas_height) = tight_canvas_size_with_headroom(&slots);
    let unchanged = (atlas_width, atlas_height) == existing_canvas && slots == existing;
    PackResult {
        atlas_width,
        atlas_height,
        slots,
        relayout: !unchanged,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: u64, w: u32, h: u32) -> WindowCaptureSpec {
        WindowCaptureSpec {
            window_id: id,
            parent_window_id: 0,
            pid: 1000,
            kind: WindowKind::Main,
            app_name: "app.exe".into(),
            title: format!("win-{id}"),
            physical_width: w,
            physical_height: h,
            logical_width: w,
            logical_height: h,
            min_logical_width: 80,
            min_logical_height: 60,
            max_logical_width: 0,
            max_logical_height: 0,
            dpi_scale: 1.0,
            rel_x: 0,
            rel_y: 0,
            corner_radius: 0,
            icon_png_b64: None,
        }
    }

    #[test]
    fn slots_are_64_aligned_and_non_overlapping() {
        let windows = vec![
            spec(1, 800, 600),
            spec(2, 700, 500),
            spec(3, 400, 300),
            spec(4, 300, 200),
        ];
        let packed = pack_slots(&windows, &[], (0, 0));
        assert_eq!(packed.truncated, 0);
        assert!(packed.relayout);
        for s in &packed.slots {
            assert_eq!(s.atlas_x % ATLAS_ALIGN, 0);
            assert_eq!(s.atlas_y % ATLAS_ALIGN, 0);
        }
        for i in 0..packed.slots.len() {
            for j in (i + 1)..packed.slots.len() {
                let a = &packed.slots[i];
                let b = &packed.slots[j];
                let overlap_x = a.atlas_x < b.atlas_x + b.atlas_w + ATLAS_PADDING
                    && b.atlas_x < a.atlas_x + a.atlas_w + ATLAS_PADDING;
                let overlap_y = a.atlas_y < b.atlas_y + b.atlas_h + ATLAS_PADDING
                    && b.atlas_y < a.atlas_y + a.atlas_h + ATLAS_PADDING;
                assert!(!(overlap_x && overlap_y), "slots overlapped: {a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn overflows_upgrade_canvas_tier() {
        let windows = vec![spec(1, 1600, 900), spec(2, 1600, 900)];
        let packed = pack_slots(&windows, &[], (0, 0));
        assert_eq!(packed.truncated, 0);
        assert_eq!(packed.slots.len(), 2);
        assert!(packed.atlas_width >= 2560);
        assert!(packed.atlas_height >= 900);
    }

    #[test]
    fn small_shrink_reuses_existing_positions_without_relayout() {
        let initial = vec![spec(1, 800, 600), spec(2, 500, 400)];
        let first = pack_slots(&initial, &[], (0, 0));
        let resized = vec![spec(1, 790, 595), spec(2, 498, 398)];
        let second = pack_slots(
            &resized,
            &first.slots,
            (first.atlas_width, first.atlas_height),
        );
        assert!(!second.relayout);
        assert_eq!(second.slots[0].atlas_x, first.slots[0].atlas_x);
        assert_eq!(second.slots[0].atlas_y, first.slots[0].atlas_y);
    }

    #[test]
    fn maximized_4k_window_fits_without_truncation() {
        for (w, h) in [(3840, 2112), (3840, 2160)] {
            let packed = pack_slots(&[spec(1, w, h)], &[], (1920, 1080));
            assert_eq!(packed.truncated, 0, "size {w}x{h} should not truncate");
            assert_eq!(packed.slots.len(), 1);
            assert_eq!((packed.atlas_width, packed.atlas_height), (3840, h));
            assert_eq!((packed.slots[0].atlas_w, packed.slots[0].atlas_h), (w, h));
        }
    }

    #[test]
    fn maximized_1080p_window_fits_in_first_tier() {
        let packed = pack_slots(&[spec(1, 1920, 1040)], &[], (0, 0));
        assert_eq!(packed.truncated, 0);
        assert_eq!(packed.slots.len(), 1);
        assert_eq!(packed.atlas_width, 1920);
        assert!(packed.atlas_height <= 1088);
        assert_eq!((packed.slots[0].atlas_w, packed.slots[0].atlas_h), (1920, 1040));
    }

    #[test]
    fn window_wider_than_tier0_upgrades_instead_of_cropping() {
        let packed = pack_slots(&[spec(1, 2400, 900)], &[], (0, 0));
        assert_eq!(packed.truncated, 0);
        assert_eq!(packed.slots.len(), 1);
        assert!(packed.atlas_width >= 2400);
        assert_eq!(packed.slots[0].atlas_w, 2400);
    }

    #[test]
    fn two_large_4k_windows_both_fit_via_uniform_scaling() {
        let packed = pack_slots(&[spec(1, 2918, 1920), spec(2, 2200, 1498)], &[], (0, 0));
        assert_eq!(packed.truncated, 0);
        assert_eq!(packed.slots.len(), 2);
        assert!(packed.atlas_width <= 3840 && packed.atlas_height <= 2160);
        for s in &packed.slots {
            assert_eq!(s.atlas_x % ATLAS_ALIGN, 0);
            assert_eq!(s.atlas_y % ATLAS_ALIGN, 0);
        }
        let a = &packed.slots[0];
        let b = &packed.slots[1];
        let overlap_x = a.atlas_x < b.atlas_x + b.atlas_w + ATLAS_PADDING
            && b.atlas_x < a.atlas_x + a.atlas_w + ATLAS_PADDING;
        let overlap_y = a.atlas_y < b.atlas_y + b.atlas_h + ATLAS_PADDING
            && b.atlas_y < a.atlas_y + a.atlas_h + ATLAS_PADDING;
        assert!(!(overlap_x && overlap_y), "scaled slots overlapped: {a:?} vs {b:?}");

        // 同规格再次打包应保持 relayout=false 避免重复清画布。
        let second = pack_slots(
            &[spec(1, 2918, 1920), spec(2, 2200, 1498)],
            &packed.slots,
            (packed.atlas_width, packed.atlas_height),
        );
        assert!(!second.relayout);
    }

    #[test]
    fn adding_and_removing_menu_keeps_main_slots_and_canvas_stable() {
        let main_win = spec(1, 1000, 700);
        let first = pack_slots(&[main_win.clone()], &[], (0, 0));
        assert!(!first.slots.is_empty());

        let mut menu = spec(99, 240, 320);
        menu.parent_window_id = 1;
        menu.kind = WindowKind::Menu;
        let with_menu = pack_slots(
            &[main_win.clone(), menu],
            &first.slots,
            (first.atlas_width, first.atlas_height),
        );
        assert!(!with_menu.relayout);
        assert_eq!(with_menu.atlas_width, first.atlas_width);
        assert_eq!(with_menu.atlas_height, first.atlas_height);
        assert_eq!(with_menu.slots[0].atlas_x, first.slots[0].atlas_x);
        assert_eq!(with_menu.slots[0].atlas_y, first.slots[0].atlas_y);

        let after_menu = pack_slots(
            &[main_win],
            &with_menu.slots,
            (with_menu.atlas_width, with_menu.atlas_height),
        );
        assert!(!after_menu.relayout);
        assert_eq!(after_menu.atlas_width, first.atlas_width);
        assert_eq!(after_menu.atlas_height, first.atlas_height);
        assert_eq!(after_menu.slots[0].atlas_x, first.slots[0].atlas_x);
        assert_eq!(after_menu.slots[0].atlas_y, first.slots[0].atlas_y);
    }

    #[test]
    fn submenu_and_parent_menu_preserve_z_order_across_reuse_and_relayout() {
        for (parent_h, sub_h) in [(520, 260), (260, 520)] {
            let main_win = spec(1, 1000, 700);
            let mut parent_menu = spec(10, 240, parent_h);
            parent_menu.parent_window_id = 1;
            parent_menu.kind = WindowKind::Menu;
            let mut sub_menu = spec(20, 220, sub_h);
            sub_menu.parent_window_id = 1;
            sub_menu.kind = WindowKind::Menu;

            let initial = pack_slots(&[main_win.clone()], &[], (0, 0));
            let with_parent = pack_slots(
                &[main_win.clone(), parent_menu.clone()],
                &initial.slots,
                (initial.atlas_width, initial.atlas_height),
            );
            let with_sub_reused = pack_slots(
                &[main_win.clone(), parent_menu.clone(), sub_menu.clone()],
                &with_parent.slots,
                (with_parent.atlas_width, with_parent.atlas_height),
            );
            let ids_reused: Vec<u64> = with_sub_reused.slots.iter().map(|s| s.window_id).collect();
            assert_eq!(ids_reused, vec![1, 10, 20]);

            // 次轮重扫且全部已存在时仍保持 [Main, Parent, Sub]。
            let next_tick = pack_slots(
                &[main_win.clone(), parent_menu.clone(), sub_menu.clone()],
                &with_sub_reused.slots,
                (with_sub_reused.atlas_width, with_sub_reused.atlas_height),
            );
            let ids_next: Vec<u64> = next_tick.slots.iter().map(|s| s.window_id).collect();
            assert_eq!(ids_next, vec![1, 10, 20]);

            // 强制全量重排（无 existing）也保持输入 Z-order。
            let full = pack_slots(&[main_win, parent_menu, sub_menu], &[], (0, 0));
            let ids_full: Vec<u64> = full.slots.iter().map(|s| s.window_id).collect();
            assert_eq!(ids_full, vec![1, 10, 20]);
        }
    }
}
