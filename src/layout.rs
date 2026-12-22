//! Squarified treemap + cushion surfaces. Every block's area is exactly proportional to its size.
use crate::render::Instance;
use crate::tree::{KINDS, SKIPPED, Tree};

const H0: f32 = 0.38; // cushion height and per-level falloff (van Wijk / WinDirStat)
const F: f32 = 0.91;

pub struct Layout {
    pub world: [f32; 2],
    pub rects: Vec<[f32; 4]>, // per node; zero for size-0 nodes
    pub instances: Vec<Instance>,
}

/// Squarified treemap (Bruls et al.). `s` sorted descending; zero sizes get empty rects.
fn squarify(s: &[u64], rect: [f32; 4], out: &mut Vec<[f32; 4]>) {
    let [mut x, mut y, mut w, mut h] = rect.map(|v| v as f64);
    let total: u64 = s.iter().sum();
    let n = s.iter().take_while(|&&v| v > 0).count();
    if total > 0 {
        let scale = w * h / total as f64;
        let mut i = 0;
        while i < n {
            let side = w.min(h).max(1e-12);
            let (mut j, mut sum, mut best) = (i, 0.0, f64::INFINITY);
            while j < n {
                let ns = sum + s[j] as f64 * scale;
                let worst = (side * side * s[i] as f64 * scale / (ns * ns)).max(ns * ns / (side * side * s[j] as f64 * scale));
                if worst > best { break; }
                best = worst; sum = ns; j += 1;
            }
            let thick = sum / side;
            let mut off = 0.0;
            for &size in &s[i..j] {
                let len = size as f64 * scale / thick;
                out.push(if w >= h { [x, y + off, thick, len] } else { [x + off, y, len, thick] }.map(|v| v as f32));
                off += len;
            }
            if w >= h { x += thick; w -= thick } else { y += thick; h -= thick }
            i = j;
        }
    }
    out.resize(out.len() + (s.len() - n.min(s.len())), [0.0; 4]);
}

fn ridge(s: &mut [f32; 4], r: [f32; 4], h: f32) {
    let (x1, x2, y1, y2) = (r[0], r[0] + r[2], r[1], r[1] + r[3]);
    if r[2] > 0.0 { s[1] += 4.0 * h * (x2 + x1) / (x2 - x1); s[0] -= 4.0 * h / (x2 - x1); }
    if r[3] > 0.0 { s[3] += 4.0 * h * (y2 + y1) / (y2 - y1); s[2] -= 4.0 * h / (y2 - y1); }
}

// shortcut: f32 world coords lose precision past ~1e5x zoom on huge trees; switch to per-focus relative coords then.
/// Lay out what's worth drawing for `view` (world rect on screen) at `ppu` pixels per world unit.
/// Folders that are off-screen or smaller than a few pixels become one solid block, so the instance count
/// is bounded by screen size, not file count. Zooming in triggers a finer layout of what's visible.
/// `focus` and its ancestors are always laid out, however small, so the app can always zoom to it.
pub fn compute(tree: &Tree, world: [f32; 2], view: [f32; 4], ppu: [f32; 2], focus: usize) -> Layout {
    let chain = tree.chain(focus);
    let mut l = Layout { world, rects: vec![[0.0; 4]; tree.nodes.len()], instances: Vec::new() };
    let px2 = 1.0 / (ppu[0] * ppu[1]); // world area of one pixel
    let clip = [view[0] - view[2], view[1] - view[3], view[2] * 3.0, view[3] * 3.0];
    let overlaps = |r: [f32; 4]| r[0] < clip[0] + clip[2] && r[0] + r[2] > clip[0] && r[1] < clip[1] + clip[3] && r[1] + r[3] > clip[1];
    let r = [0.0, 0.0, world[0], world[1]];
    let (mut sizes, mut tmp) = (Vec::new(), Vec::new());
    let mut stack = vec![(0usize, r, r, [0.0f32; 4], H0)];
    while let Some((i, rect, prect, surf, h)) = stack.pop() {
        l.rects[i] = rect;
        if tree.nodes[i].size == 0 { continue; } // the whole map can be: an empty folder, or a filter nothing matches
        let mut surf = surf;
        ridge(&mut surf, rect, h);
        let n = &tree.nodes[i];
        let area = rect[2] * rect[3];
        let block = |surf| Instance { rect, surf, prect, color: KINDS[n.kind as usize].1 };
        let on_chain = chain.contains(&i);
        if n.count == 0 || n.flags & SKIPPED != 0 || (!on_chain && (area < 16.0 * px2 || !overlaps(rect))) {
            l.instances.push(block(surf));
            continue;
        }
        let c = tree.children(i);
        sizes.clear();
        sizes.extend(tree.nodes[c.clone()].iter().map(|n| n.size));
        tmp.clear();
        squarify(&sizes, rect, &mut tmp);
        // Children are largest first, so once one is below ~2 px, all the rest are too:
        // draw the folder as a backdrop under its visible children instead of drawing each speck.
        let visible = tmp.iter().take_while(|r| r[2] * r[3] >= 2.0 * px2).count();
        if visible < tmp.len() { l.instances.push(block(surf)); }
        for (j, (k, r)) in c.zip(tmp.iter()).enumerate() {
            if j < visible || (on_chain && chain.contains(&k)) { stack.push((k, *r, rect, surf, h * F)); }
        }
    }
    l
}

/// Deepest node under world point `p`: cost is depth × siblings, not file count.
pub fn hit(tree: &Tree, rects: &[[f32; 4]], p: [f32; 2]) -> usize {
    let inside = |r: [f32; 4]| p[0] >= r[0] && p[0] < r[0] + r[2] && p[1] >= r[1] && p[1] < r[1] + r[3];
    let mut i = 0;
    'down: loop {
        if tree.nodes[i].flags & SKIPPED == 0 {
            for c in tree.children(i) {
                if rects[c][2] > 0.0 && inside(rects[c]) { i = c; continue 'down; }
            }
        }
        return i;
    }
}

/// Whether pointing at `i` on the map means the space between its drawn items: files too small to draw, not one block.
pub fn behind(tree: &Tree, rects: &[[f32; 4]], i: usize) -> bool {
    tree.nodes[i].flags & SKIPPED == 0 && tree.children(i).any(|c| rects[c][2] > 0.0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn tiny_files_are_behind_the_drawn_ones() {
        let t = crate::test_dir("behind");
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("d/full")).unwrap();
        std::fs::write(t.join("d/full/f"), vec![0u8; 4 << 20]).unwrap();
        std::fs::write(t.join("d/big"), vec![0u8; 4 << 20]).unwrap();
        for k in 0..50 { std::fs::write(t.join(format!("d/{k}")), [b'x'; 4096]).unwrap(); }
        let tree = crate::scan::scan(&t, &Default::default()).unwrap();
        // 50 x 50 pixels for 8 MB: a 4 KB file gets about one, too little to draw.
        let l = super::compute(&tree, [1000.0, 1000.0], [0.0, 0.0, 1000.0, 1000.0], [0.05, 0.05], 0);
        let id = |p: &str| tree.find(&t.join(p)).unwrap();
        let r = l.rects[id("d")];
        let corner = super::hit(&tree, &l.rects, [r[0] + r[2] - 0.5, r[1] + r[3] - 0.5]);
        assert_eq!(corner, id("d"), "over the specks: the folder itself");
        assert!(super::behind(&tree, &l.rects, corner));
        assert!(!super::behind(&tree, &l.rects, id("d/big")), "a file is a file");
        let none = super::compute(&tree.filtered(|_| false), [1000.0, 1000.0], [0.0, 0.0, 1000.0, 1000.0], [1.0, 1.0], 0);
        assert!(none.instances.is_empty(), "nothing to show: not one block as big as the map");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn areas_are_proportional_to_sizes() {
        let sizes: Vec<u64> = (0..5000u64).map(|i| (i * 7919 % 1000 + 1) * (i % 13 + 1)).collect();
        let mut s = sizes.clone();
        s.sort_by(|a, b| b.cmp(a));
        s.extend([0, 0]);
        let mut out = vec![];
        super::squarify(&s, [0.0, 0.0, 1600.0, 1000.0], &mut out);
        assert_eq!(out.len(), s.len());
        let total: u64 = s.iter().sum();
        for (r, &v) in out.iter().zip(&s) {
            let expect = v as f64 / total as f64 * 1.6e6;
            assert!((r[2] as f64 * r[3] as f64 - expect).abs() <= expect * 1e-3 + 1e-6);
        }
    }
}
