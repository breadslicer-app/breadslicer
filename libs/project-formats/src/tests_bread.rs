/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_mesh_fixtures::{cuboid_with_z_tunnel, unit_cube_mesh};
use sc_print_primitives::{MaterialId, PositiveFiniteMm, PrinterId};
use sc_scene::Scene;
use sc_scene::node::{LeafPayload, NodeKind};

use crate::bread::{
    parse_settings, read_bread_project, serialize_settings, write_bread_project_with_progress,
};
use crate::bread_file::{HollowDocument, SupportDocument, to_file};
use crate::error::{ReadProjectError, WriteBreadProjectError};
use crate::filetypes::{ProjectFileType, infer_project_file_type_from_extension};
use crate::loader::{LoadedContent, is_supported_scene_file_extension, load_scene};
use crate::messages::ReadProjectWarning;
use crate::payload::{EmbedProfiles, EmbeddedProfile, ProjectPayload, ReviewDecision};
use crate::read::read_project;
use crate::write::write_project;

/// A cube at the origin and a tunnelled cuboid beside it, as 2 leaf roots.
fn two_leaf_scene() -> Scene {
    let mut scene = Scene::new();
    for (mesh, x) in [(unit_cube_mesh(), 0.0), (cuboid_with_z_tunnel(), 5.0)] {
        let leaf = scene
            .add_leaf(
                None,
                Transform3D::Affine(AffineTransform3D::from_translation([x, 1.0, 2.0])),
                LeafPayload::Mesh(Arc::new(mesh)),
            )
            .expect("inline-mesh leaf");
        scene.add_root(leaf).expect("fresh leaf becomes a root");
    }
    scene
}

fn payload() -> ProjectPayload {
    ProjectPayload {
        printer: Some(PrinterId::new("bread-printer").unwrap()),
        resin: Some(MaterialId::new("bread-resin").unwrap()),
        first_layer_height: Some(PositiveFiniteMm::new(0.05).unwrap()),
        adaptive_layers: None,
        output_format: None,
        embedded: vec![
            EmbeddedProfile::Printer {
                id: PrinterId::new("bread-printer").unwrap(),
                bytes: b"kind = \"printer\"\nname = \"Bread\"\n".to_vec(),
            },
            EmbeddedProfile::MaterialExtension {
                id: MaterialId::new("bread-resin").unwrap(),
                bytes: b"exposure = 2.5\n".to_vec(),
            },
        ],
        review_decisions: Vec::new(),
        plates: 0,
        plate_names: Vec::new(),
        hand_placed: Vec::new(),
        groups: Vec::new(),
        hidden: Vec::new(),
        locked: Vec::new(),
        metadata: Vec::new(),
        others: Default::default(),
    }
}

fn write(scene: &Scene, payload: &ProjectPayload, supports: &[SupportDocument]) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_bread_project_with_progress(
        scene,
        payload,
        EmbedProfiles::Yes,
        supports,
        &[],
        None,
        &mut bytes,
        |_| {},
    )
    .expect("the project writes");
    bytes
}

fn leaf_meshes(scene: &Scene) -> Vec<Arc<sc_mesh_core::IndexedMesh>> {
    scene
        .roots()
        .iter()
        .map(|&id| match &scene.node(id).unwrap().kind {
            NodeKind::Leaf(LeafPayload::Mesh(mesh)) => mesh.clone(),
            other => panic!("a mesh leaf, got {other:?}"),
        })
        .collect()
}

#[test]
fn the_bread_extension_names_the_bread_format() {
    assert_eq!(
        infer_project_file_type_from_extension(Path::new("plate.BREAD")).unwrap(),
        ProjectFileType::Bread,
    );
    assert!(is_supported_scene_file_extension(Path::new("plate.bread")));
}

#[test]
fn a_bread_project_opens_with_its_hollows() {
    let scene = two_leaf_scene();
    let model = scene.roots()[0];
    let hollows = vec![HollowDocument {
        leaf: model,
        original: Arc::new(unit_cube_mesh()),
        hollower: "df".to_owned(),
        version: 1,
        document: b"how it was hollowed".to_vec(),
    }];
    let mut bytes = Vec::new();
    write_bread_project_with_progress(
        &scene,
        &payload(),
        EmbedProfiles::Yes,
        &[],
        &hollows,
        None,
        &mut bytes,
        |_| {},
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plate.bread");
    std::fs::write(&path, bytes).unwrap();
    let opened = load_scene(&path, None, |_| {}).expect("the project opens");
    let LoadedContent::Project(project) = opened.content else {
        panic!("a .bread opens as a project");
    };
    let [hollow] = project.hollows.as_slice() else {
        panic!("one hollow document");
    };
    assert_eq!(hollow.document, hollows[0].document);
    assert_eq!(project.scene.roots()[0], hollow.leaf);
}

#[test]
fn a_bread_project_opens_with_its_settings_and_supports() {
    let scene = two_leaf_scene();
    let support_leaf = scene.roots()[1];
    let supports = vec![SupportDocument {
        model: Some(scene.roots()[0]),
        leaf: support_leaf,
        generator: "df".to_owned(),
        version: 1,
        document: b"{\"state\":{}}".to_vec(),
    }];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plate.bread");
    std::fs::write(&path, write(&scene, &payload(), &supports)).unwrap();

    let mut last = None;
    let opened = load_scene(&path, None, |p| last = Some(p)).expect("the project opens");
    let last = last.expect("progress was reported");
    assert_eq!(last.done_bytes, last.total_bytes);
    assert!(opened.project_warnings.is_empty());
    let LoadedContent::Project(project) = opened.content else {
        panic!("a .bread opens as a project");
    };
    assert_eq!(project.payload, payload());
    assert!(
        project.persisted_slices.is_none(),
        "a .bread keeps no slices"
    );

    let [support] = project.supports.as_slice() else {
        panic!("one support document");
    };
    assert_eq!(support.generator, "df");
    assert_eq!(support.document, supports[0].document);
    // The model leaf keeps its mesh and pose; the support leaf comes back
    // empty, for the application to rebuild.
    let meshes = leaf_meshes(&project.scene);
    assert_eq!(meshes[0].faces(), unit_cube_mesh().faces());
    assert!(meshes[1].faces().is_empty());
    assert_eq!(support.leaf, project.scene.roots()[1]);
    assert_eq!(support.model, Some(project.scene.roots()[0]));
    for (a, b) in scene.roots().iter().zip(project.scene.roots()) {
        assert_eq!(
            scene.node(*a).unwrap().local_transform,
            project.scene.node(*b).unwrap().local_transform,
            "poses come back as saved"
        );
    }
}

#[test]
fn references_alone_are_written_without_embedding() {
    let mut bytes = Vec::new();
    write_bread_project_with_progress(
        &two_leaf_scene(),
        &payload(),
        EmbedProfiles::No,
        &[],
        &[],
        None,
        &mut bytes,
        |_| {},
    )
    .unwrap();
    let loaded = read_bread_project(Cursor::new(bytes)).unwrap();
    let payload = loaded.payload.expect("a payload");
    assert!(payload.embedded.is_empty());
    assert_eq!(payload.printer, self::payload().printer);
}

#[test]
fn the_generic_writer_writes_a_bread_project_without_slices_or_supports() {
    let mut bytes = Vec::new();
    write_project(
        &two_leaf_scene(),
        &payload(),
        EmbedProfiles::Yes,
        None,
        None,
        ProjectFileType::Bread,
        &mut Cursor::new(&mut bytes),
    )
    .unwrap();
    let loaded = read_project(&mut Cursor::new(bytes), ProjectFileType::Bread).unwrap();
    assert_eq!(loaded.payload, Some(payload()));
    assert!(loaded.supports.is_empty());
    assert!(loaded.slices.is_none());
    assert_eq!(leaf_meshes(&loaded.scene).len(), 2);
}

#[test]
fn settings_of_a_newer_version_open_the_scene_as_a_project_without_them() {
    let file = to_file(
        &two_leaf_scene(),
        Some(b"version = 99\nfuture = true\n".to_vec()),
        &[],
        &[],
        None,
        &[],
        &Default::default(),
    )
    .unwrap()
    .0;
    let bytes = bread_format::write_file(&file, Vec::new()).unwrap();
    let loaded = read_bread_project(Cursor::new(bytes)).unwrap();
    assert_eq!(
        loaded.warnings,
        [ReadProjectWarning::ProjectVersionUnsupported { version: 99 }]
    );
    assert_eq!(loaded.payload, Some(ProjectPayload::default()));
}

#[test]
fn a_profile_that_is_not_text_is_refused() {
    let mut payload = payload();
    payload.embedded = vec![EmbeddedProfile::Printer {
        id: PrinterId::new("bread-printer").unwrap(),
        bytes: vec![0xff, 0xfe],
    }];
    let err = write_bread_project_with_progress(
        &two_leaf_scene(),
        &payload,
        EmbedProfiles::Yes,
        &[],
        &[],
        None,
        &mut Vec::new(),
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(err, WriteBreadProjectError::ProfileNotUtf8 { .. }));
}

#[test]
fn a_damaged_file_is_an_error() {
    let mut bytes = write(&two_leaf_scene(), &payload(), &[]);
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    let err = read_project(&mut Cursor::new(bytes), ProjectFileType::Bread).unwrap_err();
    assert!(matches!(err, ReadProjectError::Bread(_)));
}

#[test]
fn the_review_decisions_come_back_with_the_settings() {
    let payload = ProjectPayload {
        review_decisions: vec![ReviewDecision {
            check: "suction-cup".to_owned(),
            first_layer: 249,
            last_layer: 2317,
            focus_um: [12_345, -6_789, 12_500],
        }],
        ..ProjectPayload::default()
    };
    let text = serialize_settings(&payload, EmbedProfiles::No).expect("serialized");
    let mut warnings = Vec::new();
    let parsed = parse_settings(text.as_bytes(), &mut warnings)
        .expect("parsed")
        .expect("this version");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(parsed.review_decisions, payload.review_decisions);
    // None: the settings say nothing of them.
    let none = serialize_settings(&ProjectPayload::default(), EmbedProfiles::No).expect("written");
    assert!(!none.contains("ignored"), "{none}");
}

/// How many plates the scene has comes back with the settings (#545); one
/// is not written, and settings with none read as one.
#[test]
fn the_plates_come_back_with_the_settings() {
    let payload = ProjectPayload {
        plates: 3,
        ..ProjectPayload::default()
    };
    let text = serialize_settings(&payload, EmbedProfiles::No).expect("serialized");
    let mut warnings = Vec::new();
    let parsed = parse_settings(text.as_bytes(), &mut warnings)
        .expect("parsed")
        .expect("this version");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(parsed.plates, 3);
    let one = ProjectPayload {
        plates: 1,
        ..ProjectPayload::default()
    };
    let text = serialize_settings(&one, EmbedProfiles::No).expect("written");
    assert!(!text.contains("plates"), "{text}");
    let parsed = parse_settings(text.as_bytes(), &mut Vec::new())
        .expect("parsed")
        .expect("this version");
    assert!(parsed.plates <= 1);
}

/// Where the models placed by hand stand comes back with the settings
/// (#554), and nothing is written when there are none.
#[test]
fn the_models_placed_by_hand_come_back_with_the_settings() {
    let pose = [
        1_000_000, 0, 0, 0, 1_000_000, 0, 0, 0, 1_000_000, 12_500_000, -3_250_000, 4_000_000,
    ];
    let payload = ProjectPayload {
        hand_placed: vec![pose],
        groups: vec![vec![0, 1]],
        ..ProjectPayload::default()
    };
    let text = serialize_settings(&payload, EmbedProfiles::No).expect("serialized");
    let parsed = parse_settings(text.as_bytes(), &mut Vec::new())
        .expect("parsed")
        .expect("this version");
    assert_eq!(parsed.hand_placed, vec![pose]);
    let none = serialize_settings(&ProjectPayload::default(), EmbedProfiles::No).expect("written");
    assert!(!none.contains("hand_placed"), "{none}");
}

/// The hidden and the locked models come back with the settings (#16), and
/// nothing is written when there are none.
#[test]
fn hidden_and_locked_models_come_back_with_the_settings() {
    let payload = ProjectPayload {
        hidden: vec![1, 3],
        locked: vec![0],
        ..ProjectPayload::default()
    };
    let text = serialize_settings(&payload, EmbedProfiles::No).expect("serialized");
    let parsed = parse_settings(text.as_bytes(), &mut Vec::new())
        .expect("parsed")
        .expect("this version");
    assert_eq!(parsed.hidden, vec![1, 3]);
    assert_eq!(parsed.locked, vec![0]);
    let none = serialize_settings(&ProjectPayload::default(), EmbedProfiles::No).expect("written");
    assert!(
        !none.contains("hidden") && !none.contains("locked"),
        "{none}"
    );
}

/// The conformance files of the format (`test-data/bread-conformance`).
fn conformance(kind: &str) -> Vec<std::path::PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test-data/bread-conformance")
        .join(kind);
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "bread"))
        .collect();
    files.sort();
    files
}

/// #202: every valid conformance file opens, and every invalid one is
/// refused with a message.
#[test]
fn the_conformance_files_open_or_are_refused() {
    let valid = conformance("valid");
    assert!(valid.len() >= 18, "the valid files are there");
    for path in valid {
        let bytes = std::fs::read(&path).unwrap();
        let project = match read_bread_project(Cursor::new(bytes.clone())) {
            Ok(project) => project,
            Err(e) => panic!("{} does not open: {e}", path.display()),
        };
        // Saved again without a change, it keeps what Breadslicer does not
        // own (#801): the writer checks it against the file it came from.
        let mut saved = Vec::new();
        if let Err(e) = write_bread_project_with_progress(
            &project.scene,
            project.payload.as_ref().unwrap(),
            EmbedProfiles::No,
            &project.supports,
            &project.hollows,
            None,
            &mut saved,
            |_| {},
        ) {
            panic!("{} does not save again: {e}", path.display());
        }
        let (before, after) = (
            bread_format::read_file(bytes.as_slice()).unwrap(),
            bread_format::read_file(saved.as_slice()).unwrap(),
        );
        assert_eq!(
            after.program_data.len(),
            before.program_data.len(),
            "{}",
            path.display()
        );
        assert_eq!(
            after.volumes.len(),
            before.volumes.len(),
            "{}",
            path.display()
        );
    }
    let invalid = conformance("invalid");
    assert!(invalid.len() >= 19, "the invalid files are there");
    for path in invalid {
        let bytes = std::fs::read(&path).unwrap();
        match read_bread_project(Cursor::new(bytes)) {
            Ok(_) => panic!("{} opens", path.display()),
            Err(e) => assert!(!e.to_string().is_empty()),
        }
    }
}

/// The adaptive layer heights come back with the settings (#60); off, the
/// settings say nothing of them.
#[test]
fn the_adaptive_layers_come_back_with_the_settings() {
    let mm = |value| PositiveFiniteMm::new(value).unwrap();
    let payload = ProjectPayload {
        adaptive_layers: Some(sc_print_primitives::AdaptiveLayers::new(mm(0.03), mm(0.08))),
        ..ProjectPayload::default()
    };
    let text = serialize_settings(&payload, EmbedProfiles::No).expect("serialized");
    assert!(text.contains("adaptive_layers"), "{text}");
    let mut warnings = Vec::new();
    let parsed = parse_settings(text.as_bytes(), &mut warnings)
        .expect("parsed")
        .expect("this version");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(parsed.adaptive_layers, payload.adaptive_layers);
    let none = serialize_settings(&ProjectPayload::default(), EmbedProfiles::No).expect("written");
    assert!(!none.contains("adaptive"), "{none}");
}

/// A scene of a model, imported supports, generated supports kept as a mesh,
/// and one raft for all, each told by its mesh's role (#228), with names
/// that say nothing of it.
fn scene_with_roles() -> Scene {
    use sc_mesh_core::{MeshMetadata, MeshRole};
    let mut scene = Scene::new();
    for (name, role) in [
        ("Hero", None),
        ("Pillars", Some(MeshRole::ImportedSupports)),
        ("Supports", Some(MeshRole::Supports)),
        ("Base", Some(MeshRole::Raft)),
    ] {
        let mut mesh = unit_cube_mesh();
        mesh.set_meta(Some(MeshMetadata {
            name: Some(name.to_owned()),
            role,
            ..MeshMetadata::default()
        }));
        let leaf = scene
            .add_leaf(
                None,
                Transform3D::Identity,
                LeafPayload::Mesh(Arc::new(mesh)),
            )
            .unwrap();
        scene.add_root(leaf).unwrap();
    }
    scene
}

fn roles_of(scene: &Scene) -> Vec<Option<sc_mesh_core::MeshRole>> {
    leaf_meshes(scene)
        .iter()
        .map(|mesh| mesh.meta().as_ref().and_then(|m| m.role))
        .collect()
}

/// #228: every leaf that is not a model comes back as what it was, whatever
/// its name, and a model with a support's name stays a model.
#[test]
fn the_roles_of_leaves_come_back_with_the_file() {
    use sc_mesh_core::{MeshMetadata, MeshRole};
    let mut scene = scene_with_roles();
    // A model whose file calls it "Raft" is still a model.
    let mut odd = unit_cube_mesh();
    odd.set_meta(Some(MeshMetadata {
        name: Some("Raft".to_owned()),
        ..MeshMetadata::default()
    }));
    let leaf = scene
        .add_leaf(
            None,
            Transform3D::Identity,
            LeafPayload::Mesh(Arc::new(odd)),
        )
        .unwrap();
    scene.add_root(leaf).unwrap();

    let (file, _) = to_file(&scene, None, &[], &[], None, &[], &Default::default()).unwrap();
    assert_eq!(file.roles.len(), 3, "the model leaves hold no role");
    let bytes = write(&scene, &ProjectPayload::default(), &[]);
    let opened = read_bread_project(Cursor::new(bytes)).unwrap();
    assert_eq!(
        roles_of(&opened.scene),
        vec![
            None,
            Some(MeshRole::ImportedSupports),
            Some(MeshRole::Supports),
            Some(MeshRole::Raft),
            None,
        ]
    );
}

/// #228: a file saved before roles were kept tells supports and rafts by
/// the names they carried then.
#[test]
fn a_file_without_roles_reads_them_from_the_old_names() {
    use sc_mesh_core::{MeshMetadata, MeshRole};
    let mut scene = Scene::new();
    for name in [
        "Hero",
        "Imported supports",
        "Supports (DragonFruit)",
        "Raft",
    ] {
        let mut mesh = unit_cube_mesh();
        mesh.set_meta(Some(MeshMetadata {
            name: Some(name.to_owned()),
            ..MeshMetadata::default()
        }));
        let leaf = scene
            .add_leaf(
                None,
                Transform3D::Identity,
                LeafPayload::Mesh(Arc::new(mesh)),
            )
            .unwrap();
        scene.add_root(leaf).unwrap();
    }
    let bytes = write(&scene, &ProjectPayload::default(), &[]);
    let opened = read_bread_project(Cursor::new(bytes)).unwrap();
    assert_eq!(
        roles_of(&opened.scene),
        vec![
            None,
            Some(MeshRole::ImportedSupports),
            Some(MeshRole::Supports),
            Some(MeshRole::Raft),
        ]
    );
}

/// #607: the metadata a file holds comes back, and saving it again writes
/// it back; the entries of a node that is gone by then are dropped.
#[test]
fn the_metadata_of_a_file_is_kept_across_a_save() {
    use crate::payload::FileMetadata;
    let scene = two_leaf_scene();
    let [first, second] = [scene.roots()[0], scene.roots()[1]];
    let entry = |node, key: &str, value: &str| FileMetadata {
        node,
        key: key.to_owned(),
        value: value.as_bytes().to_vec(),
    };
    let payload = ProjectPayload {
        metadata: vec![
            entry(None, "title", "Two parts"),
            entry(Some(first), "designer", "Someone"),
            entry(Some(second), "license", "CC-BY-4.0"),
            entry(Some(second), "breadslicer.note", "kept"),
        ],
        ..ProjectPayload::default()
    };
    let opened = read_bread_project(Cursor::new(write(&scene, &payload, &[]))).unwrap();
    let kept = opened.payload.unwrap().metadata;
    let roots = opened.scene.roots().to_vec();
    assert_eq!(
        kept,
        vec![
            entry(None, "title", "Two parts"),
            entry(Some(roots[0]), "designer", "Someone"),
            entry(Some(roots[1]), "license", "CC-BY-4.0"),
            entry(Some(roots[1]), "breadslicer.note", "kept"),
        ]
    );

    // The second part removed: its entries go, the rest stays.
    let mut scene = opened.scene;
    scene.remove_leaf(roots[1]).unwrap();
    let payload = ProjectPayload {
        metadata: kept,
        ..ProjectPayload::default()
    };
    let again = read_bread_project(Cursor::new(write(&scene, &payload, &[]))).unwrap();
    let root = again.scene.roots()[0];
    assert_eq!(
        again.payload.unwrap().metadata,
        vec![
            entry(None, "title", "Two parts"),
            entry(Some(root), "designer", "Someone"),
        ]
    );
}
