/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The support scorecard (#234): a corpus of scenes, a printer, their
//! slicing and review, one TSV row per scene, so two builds compare column
//! by column. Ignored by default: the corpus is a local list of
//! third-party files.
//!
//! ```text
//! SUPPORT_CARD=<corpus.tsv> SUPPORT_CARD_OUT=<out.tsv> cargo test \
//!     --profile quick-release -p sc-slicer-cli --test main support_card \
//!     -- --ignored --nocapture
//! ```
//!
//! - `SUPPORT_CARD`: the corpus, a TSV of scene name and file path.
//! - `SUPPORT_CARD_OUT`: 1 TSV row per scene there.
//! - `SUPPORT_CARD_ONLY`: comma-separated scene names to measure.
//! - `SUPPORT_CARD_PRESET`: `minis` (the default), `figures70` or `figures`.
//! - `SUPPORT_CARD_DUMP`: a folder for each scene's model and supports as
//!   one STL, to look at.
//! - `SUPPORT_CARD_THROUGH`: each support that runs through a model, told
//!   on stderr.
//!
//! `support_faces` and `mesh_ms` are the supports' meshes as their sets draw
//! them (the quickest of 3), `review_ms` the plate's slicing and review.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bread_geometry::Tree;
use bread_orient::PeelModel;
use bread_review::{
    CheckKind, PlateRegions, ReviewContext, ReviewInput, ReviewLeaf, ReviewOptions, Severity,
    SweepOptions, TipCone, check_regions,
};
use sc_geom::supports::{
    End, PrintScan, SUPPORT_MESH_NAME, SetDrawing, SupportOutcome, SupportRequest,
    is_support_mesh_name, recommended_lift_mm, scene_model_leaves, start_supports, zone_presets,
};
use sc_mesh_core::indexed_mesh::RepairPasses;
use sc_mesh_core::transform::Transform3D;
use sc_mesh_core::{IndexedMesh, IndexedTriangle, Vertex};
use sc_mesh_formats::DEFAULT_MAX_MESH_FILE_SIZE_BYTES;
use sc_print_glue::{SliceRun, SlicingParams, SupportOwners, plate_profile, slice_plate};
use sc_print_profiles::{
    EffectiveMaterial, PrinterProfile, load_material_profile_from_path,
    load_printer_profile_from_path,
};
use sc_project_formats::{LoadedContent, ProjectContent, load_scene};
use sc_scene::Scene;
use sc_scene::node::{LeafPayload, SceneMetadata};
use sc_sl1cer::profile::AaLevel;
use sc_sl1cer::{CancelToken as SliceCancel, sliceable_leaves};

const PRINTER: &str = "printers/anycubic-photon-mono-m7-pro.toml";
const MATERIAL: &str = "materials/anycubic-standard-resin-v2-50um.toml";
const LAYER_MM: f64 = 0.05;
/// Tips closer than this are a pair.
const CLOSE_TIPS_MM: f64 = 0.8;
/// How deep a shaft's axis may run into the model before it goes through.
const SHAFT_TOLERANCE_MM: f64 = 0.25;

fn profiles_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/profiles")
}

struct Entry {
    name: String,
    height_mm: Option<f32>,
    paths: Vec<PathBuf>,
    repair: bool,
}

fn read_corpus(list: &Path) -> Vec<Entry> {
    let text = std::fs::read_to_string(list).expect("read the corpus list");
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        out.push(Entry {
            name: cols[0].trim().to_owned(),
            height_mm: match cols[1].trim() {
                "-" | "" => None,
                h => Some(h.parse().expect("height in mm")),
            },
            paths: cols[2]
                .split('|')
                .map(|p| PathBuf::from(p.trim()))
                .collect(),
            repair: cols.len() == 4,
        });
    }
    out
}

fn add_mesh(scene: &mut Scene, name: &str, mesh: IndexedMesh) {
    let leaf = scene
        .add_leaf(
            Some(SceneMetadata {
                name: Some(name.to_owned()),
                ..Default::default()
            }),
            Transform3D::Identity,
            LeafPayload::Mesh(Arc::new(mesh)),
        )
        .expect("add a leaf");
    scene.add_root(leaf).expect("add a root");
}

/// The meshes of a mesh file in world space, scaled to `height_mm`.
fn load_meshes(path: &Path, height_mm: Option<f32>) -> Vec<IndexedMesh> {
    let loaded = load_scene(path, Some(DEFAULT_MAX_MESH_FILE_SIZE_BYTES), |_| {})
        .unwrap_or_else(|e| panic!("load {}: {e}", path.display()));
    let LoadedContent::Mesh(scene) = loaded.content else {
        panic!("{} is a project: list it alone", path.display());
    };
    let models: Vec<Vec<[f32; 3]>> = scene_model_leaves(&scene, None)
        .expect("bake")
        .into_iter()
        .map(|(_, m)| m.world_positions())
        .collect();
    let triangles: Vec<Vec<[u32; 3]>> = scene_model_leaves(&scene, None)
        .expect("bake")
        .into_iter()
        .map(|(_, m)| m.geometry.triangles.clone())
        .collect();
    let (lo, hi) = models
        .iter()
        .flatten()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), p| {
            (lo.min(p[2]), hi.max(p[2]))
        });
    let scale = height_mm.map_or(1.0, |h| h / (hi - lo));
    models
        .iter()
        .zip(&triangles)
        .map(|(positions, tris)| {
            let mut c = [0.0f32; 3];
            let (mut a, mut b) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
            for p in positions {
                for k in 0..3 {
                    a[k] = a[k].min(p[k]);
                    b[k] = b[k].max(p[k]);
                }
            }
            for k in 0..3 {
                c[k] = (a[k] + b[k]) * 0.5;
            }
            IndexedMesh::new(
                None,
                positions
                    .iter()
                    .map(|p| Vertex::new([0, 1, 2].map(|j| c[j] + (p[j] - c[j]) * scale)))
                    .collect(),
                tris.iter()
                    .map(|t| IndexedTriangle::from_raw_indices(*t))
                    .collect(),
            )
        })
        .collect()
}

/// The scene as the app supports it: models centred on the plate and lifted
/// by the default support lift; a project as saved, its supports dropped.
fn load_entry(entry: &Entry, printer: &PrinterProfile) -> Scene {
    let [x, y, floor_z] = printer.hardware.build_volume().floor_centre_mm();
    let lift = recommended_lift_mm(None);
    let first = &entry.paths[0];
    let is_project = entry.paths.len() == 1
        && first
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("bread"));
    if is_project {
        let loaded = load_scene(first, Some(DEFAULT_MAX_MESH_FILE_SIZE_BYTES), |_| {})
            .unwrap_or_else(|e| panic!("load {}: {e}", first.display()));
        let LoadedContent::Project(ProjectContent {
            mut scene,
            supports,
            ..
        }) = loaded.content
        else {
            unreachable!("a .bread file is a project");
        };
        for document in supports {
            scene
                .remove_leaf(document.leaf)
                .expect("drop saved supports");
        }
        if entry.repair {
            scene.repair_meshes(RepairPasses::default_repair());
        }
        return scene;
    }
    let mut scene = Scene::new();
    let mut x0 = 0.0f32;
    for path in &entry.paths {
        for mesh in load_meshes(path, entry.height_mm) {
            let lo = mesh
                .vertices()
                .iter()
                .map(|v| v.as_array()[0])
                .fold(f32::INFINITY, f32::min);
            let hi = mesh
                .vertices()
                .iter()
                .map(|v| v.as_array()[0])
                .fold(f32::NEG_INFINITY, f32::max);
            let sx = x0 - lo;
            let vertices = mesh
                .vertices()
                .iter()
                .map(|v| {
                    let p = v.as_array();
                    Vertex::new([p[0] + sx, p[1], p[2]])
                })
                .collect();
            x0 += hi - lo + 6.0;
            add_mesh(
                &mut scene,
                "model",
                IndexedMesh::new(None, vertices, mesh.faces().to_vec()),
            );
        }
    }
    if entry.repair {
        scene.repair_meshes(RepairPasses::default_repair());
    }
    scene
        .drop_at([x as f32, y as f32], (floor_z + lift) as f32)
        .expect("place on the plate");
    scene
}

#[derive(Default)]
struct Plate {
    model_mm3: f64,
    support_mm3: f64,
    raft_mm3: f64,
    resin_mm3: f64,
    peak_force_n: f64,
    islands: HashMap<String, usize>,
    island_errors: usize,
    floating_parts: usize,
    model_in_raft: usize,
}

fn ring_length(r: &sc_sl1cer::contour::ClosedRing) -> f64 {
    let v = r.vertices();
    (0..v.len())
        .map(|i| {
            let (a, b) = (v[i], v[(i + 1) % v.len()]);
            ((b.x - a.x).powi(2) + (b.y - a.y).powi(2)).sqrt()
        })
        .sum()
}

fn slice_and_review(
    scene: &Scene,
    printer: &PrinterProfile,
    material: &EffectiveMaterial,
    raft_top_mm: Option<f64>,
    tips: Vec<TipCone>,
) -> Result<Plate, String> {
    let owners: SupportOwners = sliceable_leaves(scene)
        .unwrap_or_default()
        .into_iter()
        .filter(|&leaf| {
            scene
                .node(leaf)
                .and_then(|n| n.meta.as_ref())
                .and_then(|m| m.name.as_deref())
                .is_some_and(is_support_mesh_name)
        })
        .map(|leaf| (leaf, None))
        .collect();
    let params = SlicingParams {
        layer_height_request: None,
        first_layer_height: None,
        aa_level: AaLevel::Off,
        adaptive: None,
    };
    let plate = match slice_plate(
        scene,
        printer,
        material,
        &params,
        &owners,
        &SliceCancel::new(),
        |_| {},
    ) {
        Ok(SliceRun::Completed(plate)) => plate,
        Ok(SliceRun::Cancelled) => unreachable!("never cancelled"),
        Err(err) => return Err(format!("{err:?}").chars().take(240).collect()),
    };
    let is_support = |s: &&sc_sl1cer::LeafSlices| s.leaf_name().is_some_and(is_support_mesh_name);
    let leaves_of = |supports: bool| -> Vec<ReviewLeaf<'_>> {
        plate
            .leaves()
            .iter()
            .filter(|s| is_support(s) == supports)
            .map(ReviewLeaf::from_slices)
            .collect()
    };
    let raft_top = raft_top_mm.map(|t| plate.compensated_height_mm(t));
    let input = ReviewInput::from_profile(leaves_of(false), plate.profile())
        .expect("the stacks fit the run")
        .with_raft_top_mm(raft_top)
        .with_support_lift_mm(raft_top.map(|_| recommended_lift_mm(None)))
        .with_tips(tips)
        .with_support_extent(
            0..plate.profile().layer_schedule().total_layers() as usize,
            None,
        );
    let options = ReviewOptions::default();
    let regions = PlateRegions::compute(&input, &options.sweep);
    let report = check_regions(&ReviewContext::new(&input, &regions), &options);
    let raw = SweepOptions {
        min_wall_px: 1,
        drain_width_px: 1,
        ..SweepOptions::default()
    };
    let swept = |leaves: Vec<ReviewLeaf<'_>>| {
        let input = ReviewInput::from_profile(leaves, plate.profile()).expect("the stacks fit");
        PlateRegions::compute(&input, &raw)
    };
    let models = swept(leaves_of(false));
    let supports = swept(leaves_of(true));
    let solid = swept(plate.leaves().iter().map(ReviewLeaf::from_slices).collect());
    let pixel_mm2 = input.pixel_area_mm2();
    let peel = PeelModel::default();
    let mut out = Plate::default();
    let mut z = 0.0;
    for (k, span) in input.layers().iter().enumerate() {
        let h = span.height_mm();
        z += h;
        let support_px = supports.layer(k).solid_area_px();
        let solid_px = solid.layer(k).solid_area_px();
        out.model_mm3 += models.layer(k).solid_area_px() as f64 * pixel_mm2 * h;
        out.support_mm3 += support_px as f64 * pixel_mm2 * h;
        out.resin_mm3 += solid_px as f64 * pixel_mm2 * h;
        if raft_top.is_some_and(|t| z <= t) {
            out.raft_mm3 += support_px as f64 * pixel_mm2 * h;
            continue;
        }
        let area = solid_px as f64 * pixel_mm2;
        let perimeter: f64 = plate
            .leaves()
            .iter()
            .flat_map(|leaf| leaf.stack().layers()[k].polygons())
            .map(|p| ring_length(p.outer()) + p.holes().iter().map(ring_length).sum::<f64>())
            .sum();
        let force = peel.sigma_n_per_mm2 * area + peel.perimeter_n_per_mm * perimeter;
        out.peak_force_n = out.peak_force_n.max(force);
    }
    for f in &report.findings {
        match f.check {
            CheckKind::Island => {
                *out.islands.entry(f.title.clone()).or_default() += 1;
                out.island_errors += usize::from(f.severity == Severity::Error);
            }
            CheckKind::ModelInRaft => out.model_in_raft += 1,
            _ => {}
        }
    }
    Ok(out)
}

/// How many supports run through a model: a point of a shaft's axis inside
/// it, or nearer its surface than the shaft's radius less the tolerance,
/// away from the tip and the foot that touch it on purpose.
fn through_model(outcome: &SupportOutcome, tree: &Tree) -> usize {
    outcome
        .sets
        .iter()
        .filter(|s| !matches!(s.drawing, SetDrawing::Copy { .. }))
        .flat_map(|s| s.session.set().supports.clone())
        .filter(|s| {
            let r = s.profile.shaft_mm / 2.0;
            let total = s.path_length();
            let foot = match s.end {
                End::Model { .. } => s.profile.foot_tip().length_mm,
                _ => 0.0,
            };
            let mut t = 0.0;
            while t <= total - foot {
                let p = s.point_at(t);
                let deep = r - SHAFT_TOLERANCE_MM;
                if tree.inside(p) || (deep > 0.0 && tree.nearest(p, deep).is_some()) {
                    if std::env::var_os("SUPPORT_CARD_THROUGH").is_some() {
                        eprintln!(
                            "through: id {} end {:?} contact {:?} at t {t:.2} of {total:.2} p {p:?} inside {} shaft {}",
                            s.id, s.end, s.contact, tree.inside(p), s.profile.shaft_mm
                        );
                    }
                    return true;
                }
                t += 0.25;
            }
            false
        })
        .count()
}

fn close_tip_pairs(tips: &[[f64; 3]]) -> usize {
    let cell = |p: [f64; 3]| p.map(|v| (v / CLOSE_TIPS_MM).floor() as i64);
    let mut grid: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
    for (i, p) in tips.iter().enumerate() {
        grid.entry(cell(*p)).or_default().push(i);
    }
    let mut pairs = 0;
    for (i, p) in tips.iter().enumerate() {
        let c = cell(*p);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    for &j in grid
                        .get(&[c[0] + dx, c[1] + dy, c[2] + dz])
                        .into_iter()
                        .flatten()
                    {
                        if j > i {
                            let q = tips[j];
                            let d = ((p[0] - q[0]).powi(2)
                                + (p[1] - q[1]).powi(2)
                                + (p[2] - q[2]).powi(2))
                            .sqrt();
                            pairs += usize::from(d < CLOSE_TIPS_MM);
                        }
                    }
                }
            }
        }
    }
    pairs
}

const HEADER: &str = "scene\tmodels\ttriangles\tmodel_top_mm\treview_unsupported\treview_weak\t\
review_floating_support\treview_weak_support\treview_island_errors\tfloating_parts\tmodel_in_raft\t\
tips\tclose_tip_pairs\troots\tbraces\tunplaced\tthrough_model\tsupport_mm3\traft_mm3\tmodel_mm3\t\
resin_mm3\tpeak_peel_n\tgen_ms\tsupport_faces\tmesh_ms\treview_ms";

#[test]
#[ignore = "measures a local corpus of real models; see the module docs"]
fn support_card() {
    let Some(list) = std::env::var_os("SUPPORT_CARD") else {
        eprintln!("SUPPORT_CARD is not set: nothing to measure");
        return;
    };
    let only: Option<HashSet<String>> = std::env::var("SUPPORT_CARD_ONLY")
        .ok()
        .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect());
    let dir = profiles_dir();
    let printer = load_printer_profile_from_path(&dir.join(PRINTER)).expect("printer profile");
    let material = EffectiveMaterial::from(
        load_material_profile_from_path(&dir.join(MATERIAL)).expect("material profile"),
    );
    let mut rows = vec![HEADER.to_owned()];
    for entry in read_corpus(Path::new(&list)) {
        if only.as_ref().is_some_and(|o| !o.contains(&entry.name)) {
            continue;
        }
        let scene = load_entry(&entry, &printer);
        let leaves = scene_model_leaves(&scene, None).expect("bake");
        let mut positions = Vec::new();
        let mut triangles = Vec::new();
        for (_, m) in &leaves {
            let base = positions.len() as u32;
            positions.extend(m.world_positions());
            triangles.extend(m.geometry.triangles.iter().map(|t| t.map(|i| i + base)));
        }
        let top = positions
            .iter()
            .map(|p| f64::from(p[2]))
            .fold(0.0, f64::max);
        let tree = Tree::new(&positions, &triangles);
        let pitch = printer.hardware.pixel_size_microns();
        let mut request = SupportRequest {
            layer_height_mm: LAYER_MM,
            pixel_pitch_mm: Some([pitch.x.value() / 1000.0, pitch.y.value() / 1000.0]),
            ..SupportRequest::default()
        };
        // Generate sweeps the models at the printer's pixels, as the app's
        // does; SUPPORT_CARD_NO_SCAN leaves that out, to compare.
        if std::env::var_os("SUPPORT_CARD_NO_SCAN").is_none() {
            let (p, m) = (printer.clone(), material.clone());
            let params = SlicingParams {
                layer_height_request: None,
                first_layer_height: None,
                aa_level: AaLevel::Off,
                adaptive: None,
            };
            request.scan = Some(PrintScan {
                key: String::new(),
                profile: Arc::new(move |s: &Scene| plate_profile(s, &p, &m, &params).ok()),
                plate_origin: Arc::new(|_| [0.0, 0.0]),
            });
        }
        request.settings.preset = Some(match std::env::var("SUPPORT_CARD_PRESET").as_deref() {
            Ok("figures70") => zone_presets::figures(),
            Ok("figures") => zone_presets::statues(),
            _ => zone_presets::miniatures(),
        });
        let t = Instant::now();
        let outcome = start_supports(&scene, request.clone())
            .expect("start")
            .join()
            .expect("supports");
        let made = t.elapsed();
        let mut plate_scene = scene.clone();
        for set in &outcome.sets {
            let mesh = match &set.drawing {
                SetDrawing::Copy { .. } => set.session.mesh().expect("drawn"),
                SetDrawing::Own(mesh) => Some(mesh.clone()),
                SetDrawing::Nothing => None,
            };
            if let Some(mesh) = mesh {
                add_mesh(&mut plate_scene, SUPPORT_MESH_NAME, mesh);
            }
        }
        let tips_at: Vec<[f64; 3]> = outcome
            .sets
            .iter()
            .flat_map(|s| s.session.tips())
            .map(|(_, p)| p)
            .collect();
        let cones: Vec<TipCone> = outcome
            .sets
            .iter()
            .flat_map(|set| set.session.pieces())
            .flat_map(|piece| piece.contacts)
            .flat_map(|c| {
                TipCone::stretches(
                    c.tip,
                    c.ball,
                    c.tip_radius_mm,
                    c.neck,
                    c.tip_base,
                    c.tip_base_radius_mm,
                )
            })
            .collect();
        let raft_top = request.settings.raft_top_mm();
        // The supports' meshes, as the sets draw them: their triangles, and
        // the quickest of 3 drawings.
        let mut support_faces = 0;
        let mut mesh_time = Duration::MAX;
        for _ in 0..3 {
            let t = Instant::now();
            support_faces = outcome
                .sets
                .iter()
                .filter_map(|s| s.session.mesh().ok().flatten())
                .map(|m| m.faces().len())
                .sum::<usize>();
            mesh_time = mesh_time.min(t.elapsed());
        }
        let t = Instant::now();
        let plate = slice_and_review(&plate_scene, &printer, &material, raft_top, cones);
        let reviewed = t.elapsed();
        let roots: usize = outcome.sets.iter().map(|s| s.session.root_count()).sum();
        let braces: usize = outcome
            .sets
            .iter()
            .map(|s| s.session.set().braces.len())
            .sum();
        let through = through_model(&outcome, &tree);
        let mut r = format!(
            "{}\t{}\t{}\t{:.2}\t",
            entry.name,
            leaves.len(),
            triangles.len(),
            top
        );
        match &plate {
            Ok(q) => {
                let titled = |t: &str| q.islands.get(t).copied().unwrap_or(0);
                write!(
                    r,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t",
                    titled("Unsupported island"),
                    titled("Weakly supported island"),
                    titled("Floating support"),
                    titled("Weakly held support"),
                    q.island_errors,
                    q.floating_parts,
                    q.model_in_raft
                )
                .unwrap();
            }
            Err(_) => r.push_str(&"-\t".repeat(7)),
        }
        write!(
            r,
            "{}\t{}\t{}\t{}\t{}\t{}\t",
            tips_at.len(),
            close_tip_pairs(&tips_at),
            roots,
            braces,
            outcome.unplaced,
            through
        )
        .unwrap();
        match &plate {
            Ok(q) => write!(
                r,
                "{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.2}\t",
                q.support_mm3, q.raft_mm3, q.model_mm3, q.resin_mm3, q.peak_force_n
            )
            .unwrap(),
            Err(e) => {
                eprintln!("  {}: does not slice: {e}", entry.name);
                r.push_str(&"-\t".repeat(5));
            }
        }
        write!(
            r,
            "{:.0}\t{}\t{:.0}\t{:.0}",
            ms(made),
            support_faces,
            ms(mesh_time),
            ms(reviewed)
        )
        .unwrap();
        eprintln!("{r}");
        rows.push(r);
        if let Ok(dir) = std::env::var("SUPPORT_CARD_DUMP") {
            let mut supports = Vec::new();
            for set in &outcome.sets {
                if let Ok(Some(mesh)) = set.session.mesh() {
                    supports.push(mesh);
                }
            }
            let _ = std::fs::create_dir_all(&dir);
            write_stl(
                &Path::new(&dir).join(format!("{}.stl", entry.name)),
                &positions,
                &triangles,
                &supports,
            );
            eprintln!("  model faces {}", triangles.len());
        }
    }
    if let Ok(out) = std::env::var("SUPPORT_CARD_OUT") {
        std::fs::write(out, rows.join("\n") + "\n").expect("write the card");
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// The model and its supports as one binary STL.
fn write_stl(path: &Path, p: &[[f32; 3]], t: &[[u32; 3]], supports: &[IndexedMesh]) {
    let mut tris: Vec<[[f32; 3]; 3]> = t.iter().map(|f| f.map(|i| p[i as usize])).collect();
    for mesh in supports {
        tris.extend(
            mesh.faces()
                .iter()
                .map(|f| f.vertices.map(|i| mesh.vertices()[usize::from(i)].coords())),
        );
    }
    let mut out = vec![0u8; 80];
    out.extend((tris.len() as u32).to_le_bytes());
    for tri in tris {
        out.extend([0u8; 12]);
        for v in tri {
            for c in v {
                out.extend(c.to_le_bytes());
            }
        }
        out.extend([0u8; 2]);
    }
    std::fs::write(path, out).expect("write the STL");
}
