/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The stages measured. Each prepares what it needs outside the timing and
//! gives back the call to time.

use std::path::Path;
use std::sync::Arc;

use bread_cut::{CutModel, Plane};
use bread_geometry::Tree;
use bread_hollow_engine::mesh::{IndexedMesh as HollowMesh, Vec3};
use bread_hollow_engine::{CavityPlan, Control, GridAsk, HollowModel};
use bread_islands::{HangingQuery, ScanControl, ScanSettings, scan};
use sc_geom::supports::{PrintScan, SupportRequest, start_supports, zone_presets};
use sc_mesh_core::IndexedMesh;
use sc_mesh_core::indexed_mesh::repair::{RepairPasses, repaired_copy};
use sc_mesh_core::transform::Transform3D;
use sc_print_glue::{
    SliceRun, SlicedPlate, SlicingParams, SupportOwners, plate_profile, slice_plate,
};
use sc_print_profiles::{
    EffectiveMaterial, PrinterProfile, load_material_profile_from_path,
    load_printer_profile_from_path,
};
use sc_scene::Scene;
use sc_scene::node::LeafPayload;
use sc_sl1cer::CancelToken;
use sc_sl1cer::profile::AaLevel;
use sc_sla_formats::RasterSetup;
use sc_sla_formats::layer_images::write_layer_images;

use crate::model;

const PRINTER: &str = "printers/anycubic-photon-mono-m7-pro.toml";
const MATERIAL: &str = "materials/anycubic-standard-resin-v2-50um.toml";
const LAYER_MM: f64 = 0.05;

/// FNV-1a, 4 bytes at a time.
struct Digest(u64);

impl Digest {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn eat(&mut self, x: u32) {
        for b in x.to_le_bytes() {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn number(&mut self, x: f64) {
        let bits = x.to_bits();
        self.eat(bits as u32);
        self.eat((bits >> 32) as u32);
    }

    fn mesh(&mut self, mesh: &IndexedMesh) {
        for v in mesh.vertices() {
            v.as_array().iter().for_each(|c| self.eat(c.to_bits()));
        }
        for f in mesh.faces() {
            f.vertices.iter().for_each(|v| self.eat(v.get()));
        }
    }
}

/// What a stage made, to tell two builds' results apart.
pub(crate) enum Made {
    Meshes(Vec<IndexedMesh>),
    Hollow(HollowMesh),
    /// Every number of the result, in order.
    Numbers(Vec<f64>),
    Plate(Box<SlicedPlate>),
}

impl Made {
    pub(crate) fn digest(&self) -> u64 {
        let mut d = Digest::new();
        match self {
            Self::Meshes(meshes) => meshes.iter().for_each(|m| d.mesh(m)),
            Self::Hollow(mesh) => {
                for p in &mesh.positions {
                    [p.x, p.y, p.z].iter().for_each(|c| d.eat(c.to_bits()));
                }
                mesh.triangles.iter().flatten().for_each(|&v| d.eat(v));
            }
            Self::Numbers(all) => all.iter().for_each(|&x| d.number(x)),
            Self::Plate(plate) => {
                for polygon in plate
                    .leaves()
                    .iter()
                    .flat_map(|leaf| leaf.stack().layers())
                    .flat_map(|layer| layer.polygons())
                {
                    for ring in std::iter::once(polygon.outer()).chain(polygon.holes()) {
                        for v in ring.vertices() {
                            d.number(v.x);
                            d.number(v.y);
                        }
                    }
                }
            }
        }
        d.0
    }
}

/// What the stages work on, made once per triangle count.
pub(crate) struct Inputs {
    pub(crate) triangles: usize,
    mesh: Arc<IndexedMesh>,
    printer: Arc<PrinterProfile>,
    material: Arc<EffectiveMaterial>,
}

impl Inputs {
    pub(crate) fn new(triangles: usize) -> Self {
        let mesh = model::figure(triangles);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/profiles");
        Self {
            triangles: mesh.faces().len(),
            mesh: Arc::new(mesh),
            printer: Arc::new(
                load_printer_profile_from_path(&dir.join(PRINTER)).expect("the printer's profile"),
            ),
            material: Arc::new(EffectiveMaterial::from(
                load_material_profile_from_path(&dir.join(MATERIAL)).expect("the resin's profile"),
            )),
        }
    }

    fn soup(&self) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        (
            self.mesh.vertices().iter().map(|v| *v.as_array()).collect(),
            self.mesh
                .faces()
                .iter()
                .map(|f| f.vertices.map(|v| v.get()))
                .collect(),
        )
    }

    /// The model alone on the plate, in the middle, at its own height.
    fn scene(&self) -> Scene {
        let mut scene = Scene::new();
        let leaf = scene
            .add_leaf(
                None,
                Transform3D::Identity,
                LeafPayload::Mesh(Arc::clone(&self.mesh)),
            )
            .expect("a leaf");
        scene.add_root(leaf).expect("a root");
        let [x, y, floor] = self.printer.hardware.build_volume().floor_centre_mm();
        scene
            .drop_at([x as f32, y as f32], (floor + 5.0) as f32)
            .expect("a place on the plate");
        scene
    }

    fn slice(&self, scene: &Scene) -> SlicedPlate {
        let run = slice_plate(
            scene,
            &self.printer,
            &self.material,
            &slicing(),
            &SupportOwners::default(),
            &CancelToken::new(),
            |_| {},
        );
        match run {
            Ok(SliceRun::Completed(plate)) => plate,
            Ok(SliceRun::Cancelled) => unreachable!("never cancelled"),
            Err(why) => panic!("the model slices: {why:?}"),
        }
    }
}

fn slicing() -> SlicingParams {
    SlicingParams {
        layer_height_request: None,
        first_layer_height: None,
        aa_level: AaLevel::Off,
        adaptive: None,
    }
}

type Run<'a> = Box<dyn Fn() -> Made + 'a>;

pub(crate) struct Stage {
    pub(crate) name: &'static str,
    pub(crate) prepare: fn(&Inputs) -> Run<'_>,
}

pub(crate) const STAGES: &[Stage] = &[
    Stage {
        name: "repair",
        prepare: repair,
    },
    Stage {
        name: "tree",
        prepare: tree,
    },
    Stage {
        name: "cut",
        prepare: cut,
    },
    Stage {
        name: "hollow",
        prepare: hollow,
    },
    Stage {
        name: "islands",
        prepare: islands,
    },
    Stage {
        name: "supports",
        prepare: supports,
    },
    Stage {
        name: "slice",
        prepare: slice,
    },
    Stage {
        name: "raster-aa",
        prepare: raster_aa,
    },
];

/// Repairs the figure as a bad file brings it.
fn repair(inputs: &Inputs) -> Run<'_> {
    let damaged = model::damaged(&inputs.mesh);
    Box::new(move || {
        let (_, mesh) = repaired_copy(&damaged, RepairPasses::default_repair());
        Made::Meshes(vec![mesh.expect("something to repair")])
    })
}

/// Builds the search tree and asks 20,000 nearest points of it.
fn tree(inputs: &Inputs) -> Run<'_> {
    let (positions, triangles) = inputs.soup();
    Box::new(move || {
        let tree = Tree::new(&positions, &triangles);
        let step = (positions.len() / 20_000).max(1);
        Made::Numbers(
            positions
                .iter()
                .step_by(step)
                .map(|p| {
                    let out = [
                        f64::from(p[0]) * 1.02,
                        f64::from(p[1]) * 1.02,
                        f64::from(p[2]),
                    ];
                    tree.nearest(out, 5.0).map_or(-1.0, |near| near.distance)
                })
                .collect(),
        )
    })
}

/// Cuts the figure in two through its middle, both halves closed.
fn cut(inputs: &Inputs) -> Run<'_> {
    let plane = Plane::through([0.0, 0.0, 27.1], [0.3, 0.1, 1.0]).expect("a plane");
    Box::new(move || {
        let section = CutModel::new(Arc::clone(&inputs.mesh))
            .and_then(|model| model.section(plane))
            .expect("the plane crosses the model");
        let every = vec![true; section.pieces().len()];
        Made::Meshes(section.cut(&every).expect("a cut").pieces)
    })
}

/// Hollows the figure with the default wall.
fn hollow(inputs: &Inputs) -> Run<'_> {
    let (positions, triangles) = inputs.soup();
    let mesh = HollowMesh {
        positions: positions
            .iter()
            .map(|p| Vec3::new(p[0], p[1], p[2]))
            .collect(),
        triangles,
    };
    Box::new(move || {
        let model = HollowModel::prepare(mesh.clone(), &GridAsk::default(), None, Control::none())
            .expect("room for the grid");
        let carved = model
            .carve(&CavityPlan::default(), &[], Control::none())
            .expect("a hollow");
        Made::Hollow(carved.mesh)
    })
}

/// Finds where the figure starts in thin air, at the printer's pixels.
fn islands(inputs: &Inputs) -> Run<'_> {
    let (positions, triangles) = inputs.soup();
    let pitch = inputs.printer.hardware.pixel_size_microns();
    let settings = ScanSettings {
        layer_height_mm: LAYER_MM,
        cell_mm: pitch.x.value() / 1000.0,
        hold_distance_mm: LAYER_MM,
        hanging: HangingQuery {
            section_heights_mm: vec![0.5, 1.0],
            volume_enough_mm3: 50.0,
        },
        ledges: false,
    };
    Box::new(move || {
        let found = scan(&positions, &triangles, &settings, &ScanControl::default())
            .expect("never cancelled");
        Made::Numbers(
            found
                .iter()
                .flat_map(|start| {
                    let [x, y, z] = start.anchor;
                    [x, y, z, start.first_area_mm2, start.growth_area_mm2]
                })
                .collect(),
        )
    })
}

/// Generates the figure's supports and draws them, as Generate does.
fn supports(inputs: &Inputs) -> Run<'_> {
    let scene = inputs.scene();
    let pitch = inputs.printer.hardware.pixel_size_microns();
    let (printer, material) = (Arc::clone(&inputs.printer), Arc::clone(&inputs.material));
    let mut request = SupportRequest {
        layer_height_mm: LAYER_MM,
        pixel_pitch_mm: Some([pitch.x.value() / 1000.0, pitch.y.value() / 1000.0]),
        scan: Some(PrintScan {
            key: String::new(),
            profile: Arc::new(move |s: &Scene| {
                plate_profile(s, &printer, &material, &slicing()).ok()
            }),
            plate_origin: Arc::new(|_| [0.0, 0.0]),
        }),
        ..SupportRequest::default()
    };
    request.settings.preset = Some(zone_presets::miniatures());
    Box::new(move || {
        let outcome = start_supports(&scene, request.clone())
            .expect("a scene to support")
            .join()
            .expect("supports");
        Made::Meshes(
            outcome
                .sets
                .iter()
                .filter_map(|set| set.session.mesh().expect("drawn"))
                .collect(),
        )
    })
}

/// Cuts the figure into layers.
fn slice(inputs: &Inputs) -> Run<'_> {
    let scene = inputs.scene();
    Box::new(move || Made::Plate(Box::new(inputs.slice(&scene))))
}

/// Draws every layer's pixels with 4x anti-aliasing, as a printer file does.
fn raster_aa(inputs: &Inputs) -> Run<'_> {
    let plate = inputs.slice(&inputs.scene());
    let raster = RasterSetup::from_profile(plate.profile()).with_aa(AaLevel::X4);
    Box::new(move || {
        let mut all = Vec::new();
        for leaf in plate.leaves() {
            write_layer_images::<_, std::convert::Infallible>(
                leaf.stack(),
                &raster,
                1,
                |_, runs| {
                    let mut d = Digest::new();
                    for run in runs {
                        d.eat(run.length);
                        d.eat(u32::from(run.value));
                    }
                    d.0 as f64
                },
                |_, layer| {
                    all.push(layer);
                    Ok(())
                },
            )
            .unwrap_or_else(|never| match never {});
        }
        Made::Numbers(all)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every stage runs on a small figure, makes something, and makes the
    /// same twice: otherwise its digest would tell nothing.
    #[test]
    fn every_stage_gives_the_same_result_twice() {
        let inputs = Inputs::new(4_000);
        let nothing = Digest::new().0;
        for stage in STAGES {
            let run = (stage.prepare)(&inputs);
            let first = run().digest();
            assert_ne!(first, nothing, "{} makes something", stage.name);
            assert_eq!(first, run().digest(), "{} twice", stage.name);
        }
    }
}
