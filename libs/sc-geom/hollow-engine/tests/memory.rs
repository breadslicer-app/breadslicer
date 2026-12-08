/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! How much memory a hollow takes per grid cell, at its peak: what
//! `CELL_COST_BYTES` must cover. The test binary counts every allocation;
//! the report runs a prepare, a show and a carve and divides the peak heap
//! growth by the cells.
//!
//! ```text
//! [SC_MEMORY_STL=model.stl] [SC_MEMORY_HEIGHT=91] \
//!   cargo test -p bread-hollow-engine --test main peak_bytes_per_cell -- --ignored --nocapture
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use bread_hollow_engine::mesh::{IndexedMesh, Vec3};
use bread_hollow_engine::shapes::{icosphere, read_binary_stl};
use bread_hollow_engine::{CELL_COST_BYTES, CavityPlan, Control, GridAsk, HollowModel};

/// Bytes held now, and the most held since the last reset.
static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct Counting;

fn grew(by: usize) {
    let now = NOW.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// The system allocator, counting what it hands out.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded as is.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded as is.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded as is.
        unsafe { System.dealloc(ptr, layout) };
        NOW.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded as is.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            NOW.fetch_sub(layout.size(), Ordering::Relaxed);
            grew(new_size);
        }
        p
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn posed(mut mesh: IndexedMesh, height: f32) -> IndexedMesh {
    let bbox = mesh.bbox();
    let centre = bbox.center();
    let scale = height / (bbox.max.z - bbox.min.z);
    for p in &mut mesh.positions {
        *p = Vec3::new(
            (p.x - centre.x) * scale,
            (p.y - centre.y) * scale,
            (p.z - centre.z) * scale,
        );
    }
    mesh
}

/// The peak heap growth of a prepare, a show and a carve of `mesh` at
/// `cell`, its cells, and the mesh bytes of the result (source, cavity,
/// joined result).
fn peak(mesh: IndexedMesh, cell: f32) -> (usize, usize, usize) {
    let before = NOW.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let ask = GridAsk {
        cell_mm: cell,
        max_cells_per_side: u16::MAX,
        max_bytes: usize::MAX,
    };
    let model = HollowModel::prepare(mesh, &ask, None, Control::none()).unwrap();
    let plan = CavityPlan::default();
    let view = model.show(&plan, Control::none()).unwrap();
    let carved = model.carve(&plan, &[], Control::none()).unwrap();
    let bytes = |m: &IndexedMesh| m.positions.len() * 12 + m.triangles.len() * 12;
    let meshes =
        bytes(model.source()) + bytes(&view.wall) + bytes(&carved.mesh) + bytes(&carved.cavity);
    let cells = model.grid().dims.iter().product();
    drop((view, carved, model));
    (PEAK.load(Ordering::Relaxed) - before, cells, meshes)
}

#[test]
#[ignore = "a report, run alone: every allocation of the binary is counted"]
fn peak_bytes_per_cell() {
    let mut cases: Vec<(String, IndexedMesh, f32)> = vec![
        ("sphere 40 mm".into(), icosphere(20.0, 3), 0.3),
        ("sphere 40 mm".into(), icosphere(20.0, 3), 0.2),
    ];
    if let Ok(path) = std::env::var("SC_MEMORY_STL") {
        let height = std::env::var("SC_MEMORY_HEIGHT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(91.0);
        let mesh = posed(
            read_binary_stl(&std::fs::read(&path).expect("the STL")).expect("binary"),
            height,
        );
        for cell in [0.7, 0.5] {
            cases.push((path.clone(), mesh.clone(), cell));
        }
    }
    println!("model\tcell\tcells\tpeak_MB\tmeshes_MB\tbytes_per_cell_less_meshes\tCELL_COST_BYTES");
    for (name, mesh, cell) in cases {
        let (peak, cells, meshes) = peak(mesh, cell);
        println!(
            "{name}\t{cell}\t{cells}\t{:.0}\t{:.0}\t{:.1}\t{CELL_COST_BYTES}",
            peak as f64 / 1e6,
            meshes as f64 / 1e6,
            peak.saturating_sub(meshes) as f64 / cells as f64,
        );
    }
}
