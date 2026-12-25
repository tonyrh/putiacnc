//! Taking cut-off pieces (the waste) out of the simulated stock, so the preview can show the finished part alone.
//! The stock is a height field: a piece is a connected patch of cells that the cuts have not taken to the bottom.
use crate::sim::Sim;

/// Patches smaller than this (mm²) are crumbs between cuts, not pieces: they go as soon as anything is removed.
const CRUMB: f64 = 4.0;

/// Removes from `z` (a copy of `sim.z`) the pieces under the points in `seeds`. `sever` is the same stock replayed with its
/// holding tabs cut (`Sim::flatten_tabs`). The last piece is never removed. Returns how many pieces went; when it is not
/// zero the tabs and crumbs are gone too.
pub fn remove(sim: &Sim, sever: &Sim, z: &mut [f32], seeds: &[[f64; 2]]) -> usize {
    let (nx, ny) = (sim.nx, sim.ny);
    let bottom = -sim.t as f32;
    let cut = |i: usize| sim.z[i] <= bottom + 1e-4 || sever.z[i] <= bottom + 1e-4;
    // label the patches: 0 = cut through or not visited yet
    let mut label = vec![0u32; nx * ny];
    let mut size: Vec<usize> = vec![0];
    let mut stack = Vec::new();
    for start in 0..nx * ny {
        if label[start] != 0 || cut(start) { continue; }
        let id = size.len() as u32;
        let mut n = 0;
        label[start] = id;
        stack.push(start);
        while let Some(i) = stack.pop() {
            n += 1;
            let (x, y) = (i % nx, i / nx);
            for j in [(x > 0).then(|| i - 1), (x + 1 < nx).then(|| i + 1), (y > 0).then(|| i - nx), (y + 1 < ny).then(|| i + nx)].into_iter().flatten() {
                if label[j] == 0 && !cut(j) { label[j] = id; stack.push(j); }
            }
        }
        size.push(n);
    }
    let big = |id: usize| size[id] as f64 * sim.cell * sim.cell >= CRUMB;
    let mut left = (1..size.len()).filter(|&id| big(id)).count();
    let mut gone = vec![false; size.len()];
    let mut removed = 0;
    for s in seeds {
        let (x, y) = ((s[0] / sim.cell).round(), (s[1] / sim.cell).round());
        if x < 0.0 || y < 0.0 || x >= nx as f64 || y >= ny as f64 { continue; }
        let id = label[y as usize * nx + x as usize] as usize;
        if id == 0 || !big(id) || gone[id] || left < 2 { continue; }
        gone[id] = true;
        left -= 1;
        removed += 1;
    }
    if removed > 0 {
        for (i, v) in z.iter_mut().enumerate() {
            let id = label[i] as usize;
            if (id == 0 && sever.z[i] <= bottom + 1e-4) || (id != 0 && (gone[id] || !big(id))) { *v = bottom; }
        }
    }
    removed
}

/// Where a ray from `eye` along `dir` first meets the material in `z`: the point (x, y) on the stock, or `None` when it
/// passes beside the stock or goes through where nothing is left.
pub fn pick(sim: &Sim, z: &[f32], eye: [f64; 3], dir: [f64; 3]) -> Option<[f64; 2]> {
    let (lo, hi) = ([0.0, 0.0, -sim.t], [sim.w, sim.h, 0.0]);
    let (mut t0, mut t1) = (0.0_f64, f64::INFINITY);
    for i in 0..3 {
        let d = if dir[i].abs() < 1e-9 { 1e-9 } else { dir[i] };
        let (a, b) = ((lo[i] - eye[i]) / d, (hi[i] - eye[i]) / d);
        t0 = t0.max(a.min(b));
        t1 = t1.min(a.max(b));
    }
    if t1 < t0 { return None; }
    let steps = ((t1 - t0) / (sim.cell * 0.5)).ceil().max(1.0) as usize;
    for k in 0..=steps {
        let t = t0 + (t1 - t0) * k as f64 / steps as f64;
        let p = [eye[0] + dir[0] * t, eye[1] + dir[1] * t, eye[2] + dir[2] * t];
        let ix = ((p[0] / sim.cell).round().max(0.0) as usize).min(sim.nx - 1);
        let iy = ((p[1] / sim.cell).round().max(0.0) as usize).min(sim.ny - 1);
        let h = z[iy * sim.nx + ix] as f64;
        if h > -sim.t + 1e-4 && p[2] <= h + 1e-4 { return Some([ix as f64 * sim.cell, iy as f64 * sim.cell]); }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 100 × 50 stock cut in two by a 4 mm slot at x = 50, with a tab left in the slot.
    fn cut_in_two() -> (Sim, Sim) {
        let data = crate::shapes::blank_project().data;
        let mut sim = Sim::new(&data, 20_000);
        let (nx, ny, cell, bottom) = (sim.nx, sim.ny, sim.cell, -sim.t as f32);
        let mut sever = Sim::new(&data, 20_000);
        for iy in 0..ny {
            for ix in 0..nx {
                if (ix as f64 * cell - 50.0).abs() <= 2.0 {
                    sever.z[iy * nx + ix] = bottom;
                    let tab = (iy as f64 * cell - 25.0).abs() < 3.0;
                    sim.z[iy * nx + ix] = if tab { bottom / 2.0 } else { bottom };
                }
            }
        }
        (sim, sever)
    }

    fn height(s: &Sim, z: &[f32], x: f64, y: f64) -> f32 { z[(y / s.cell).round() as usize * s.nx + (x / s.cell).round() as usize] }

    #[test]
    fn a_piece_held_by_a_tab_goes_with_the_tab() {
        let (sim, sever) = cut_in_two();
        let mut z = sim.z.clone();
        assert_eq!(remove(&sim, &sever, &mut z, &[[80.0, 20.0]]), 1);
        assert_eq!(height(&sim, &z, 80.0, 20.0), -sim.t as f32);
        assert_eq!(height(&sim, &z, 50.0, 25.0), -sim.t as f32);
        assert_eq!(height(&sim, &z, 20.0, 20.0), 0.0);
    }

    #[test]
    fn the_last_piece_stays() {
        let (sim, sever) = cut_in_two();
        let mut z = sim.z.clone();
        assert_eq!(remove(&sim, &sever, &mut z, &[[80.0, 20.0], [20.0, 20.0]]), 1);
        assert_eq!(height(&sim, &z, 20.0, 20.0), 0.0);
    }

    #[test]
    fn a_ray_hits_material_and_passes_where_there_is_none() {
        let (sim, _) = cut_in_two();
        let hit = pick(&sim, &sim.z, [80.0, 20.0, 100.0], [0.0, 0.0, -1.0]).unwrap();
        assert!((hit[0] - 80.0).abs() < sim.cell && (hit[1] - 20.0).abs() < sim.cell);
        assert!(pick(&sim, &sim.z, [50.0, 5.0, 100.0], [0.0, 0.0, -1.0]).is_none());
        assert!(pick(&sim, &sim.z, [200.0, 20.0, 100.0], [0.0, 0.0, -1.0]).is_none());
    }
}
