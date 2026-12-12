//! What a step of the layer slider costs on a real project: the cap that
//! closes the 3D cut, and the picture of the layer beside the view. Run by
//! hand with `BREADSLICER_LAYER_TIMING_BREAD=<file.bread>`, `--ignored
//! --nocapture`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use sc_print_primitives::{AaLevel, MaterialId, PrinterId};

use crate::build_volume::BuildVolume;

/// Minimum, median and worst of `times`, in ms.
fn spread(times: &mut [Duration]) -> String {
    times.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    format!(
        "min {:.1} ms, median {:.1} ms, worst {:.1} ms",
        ms(times[0]),
        ms(times[times.len() / 2]),
        ms(times[times.len() - 1])
    )
}

#[test]
#[ignore = "timing, needs BREADSLICER_LAYER_TIMING_BREAD"]
fn a_layer_step_costs() {
    let path = PathBuf::from(std::env::var("BREADSLICER_LAYER_TIMING_BREAD").expect("a .bread"));
    let loaded = sc_project_formats::load_scene(&path, None, |_| {}).expect("it opens");
    let sc_project_formats::LoadedContent::Project(mut project) = loaded.content else {
        panic!("a .bread is a project")
    };
    let restored = crate::support_persist::restore_supports(&mut project.scene, project.supports);
    assert!(restored.failures.is_empty(), "{:?}", restored.failures);
    let printer = PrinterId::new("anycubic-photon-mono-m7-pro").expect("valid id");
    let resin = MaterialId::new("anycubic-standard-resin-grey-50um").expect("valid id");
    let (printer_profile, material) =
        crate::slice_projection::load_selected_profiles(&printer, &resin).expect("profiles");
    let params = sc_print_glue::SlicingParams {
        layer_height_request: None,
        first_layer_height: None,
        aa_level: AaLevel::Off,
        adaptive: None,
    };
    let run = sc_print_glue::slice_plate(
        &project.scene,
        &printer_profile,
        &material,
        &params,
        &sc_print_glue::SupportOwners::new(),
        &sc_sl1cer::CancelToken::default(),
        |_| {},
    )
    .expect("the plate slices");
    let sc_print_glue::SliceRun::Completed(plate) = run else {
        panic!("not cancelled")
    };
    let contours = plate.merge().expect("one grid");
    let layers = contours.stack().layers();
    let volume = BuildVolume::new(223.642, 126.976, 230.0);
    let polygons: usize = layers.iter().map(|l| l.polygons().len()).max().unwrap_or(0);
    eprintln!(
        "{}: {} layers, up to {polygons} polygons on one",
        path.display(),
        layers.len()
    );
    let step = (layers.len() / 200).max(1);
    let (mut cap, mut raster, mut rgba, mut image) = (vec![], vec![], vec![], vec![]);
    for layer in layers.iter().step_by(step) {
        let t = Instant::now();
        let shape = crate::slice_cap::build_cap_shape(layer, &[], &volume);
        cap.push(t.elapsed());
        std::hint::black_box(shape);
        let t = Instant::now();
        let Some(r) = crate::slice_cap::build_cap_raster(layer, &volume) else {
            continue;
        };
        raster.push(t.elapsed());
        let t = Instant::now();
        let buffer = crate::slice_cap::cap_raster_to_rgba(&r);
        rgba.push(t.elapsed());
        let t = Instant::now();
        std::hint::black_box(slint::Image::from_rgba8(buffer));
        image.push(t.elapsed());
    }
    // The pane zoomed in: the layer at the printer's pixels, as its file
    // has them, and the picture of it at Fit.
    for aa in [AaLevel::Off, AaLevel::X8] {
        let setup = sc_print_glue::export::export_raster(&contours, &printer_profile, aa);
        let (mut rasterised, mut indexed, mut fitted) = (vec![], vec![], vec![]);
        for layer in layers.iter().step_by(step * 4) {
            let t = Instant::now();
            let raster = sc_sla_formats::layer_images::layer_pixels(layer, &setup);
            rasterised.push(t.elapsed());
            let t = Instant::now();
            let pixels = crate::layer_pixels::PixelLayer::new(&raster, &setup);
            indexed.push(t.elapsed());
            let (w, h) = pixels.size();
            let fit = crate::layer_pixels::View {
                u0: 0.0,
                v0: 0.0,
                u1: 1.0,
                v1: 1.0,
                shown_width: 1200.0,
                shown_height: 1200.0 * h as f32 / w as f32,
            };
            let t = Instant::now();
            std::hint::black_box(crate::layer_pixels::tile(
                &pixels,
                fit,
                &[],
                &pixels.stored_greys(None),
            ));
            fitted.push(t.elapsed());
        }
        eprintln!("pixels {aa:?} raster:  {}", spread(&mut rasterised));
        eprintln!("pixels {aa:?} index:   {}", spread(&mut indexed));
        eprintln!("pixels {aa:?} fit tile: {}", spread(&mut fitted));
    }
    eprintln!("3D cap triangles: {}", spread(&mut cap));
    eprintln!("pane raster:      {}", spread(&mut raster));
    eprintln!("pane to RGBA:     {}", spread(&mut rgba));
    eprintln!("pane image:       {}", spread(&mut image));
}
