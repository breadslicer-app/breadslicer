/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! What other programs keep in a `.bread` file (#801, spec v3 section 7.4):
//! their program data (`PROG`), their volumes (`VOLM`), their paint (`SURF`
//! entries that name another program) and the chunks this build does not
//! know. Breadslicer never reads or changes any of it: it carries it from
//! opening to saving, each entry tied to the node it is about, so a node
//! that moves keeps its entries and a node removed takes them with it.
//!
//! The chunks this build does not know may name nodes or meshes by an index
//! nobody here can read, so they go back only when the save keeps every
//! node and mesh where the file had it; otherwise they are dropped, as the
//! spec allows.
//!
//! A file that holds such data also keeps a light copy of itself, its
//! meshes left out but those of the volumes, so the save can be checked
//! against it with the crate's ownership rules before it is written.

use std::sync::{Arc, Weak};

use bread_format as bf;
use sc_mesh_core::indexed_mesh::IndexedMesh;
use sc_scene::{MeshResourceId, NodeId};

/// What other programs keep in the file a scene was opened from.
#[derive(Clone, Debug, Default)]
pub struct OtherPrograms {
    /// Program data, each about a node or, with `None`, the whole file.
    pub(crate) program_data: Vec<(Option<NodeId>, bf::ProgramEntry)>,
    /// Volumes, each with its model and its mesh.
    pub(crate) volumes: Vec<(NodeId, Arc<IndexedMesh>, bf::VolumeEntry)>,
    /// Paint of other programs, each with its leaf.
    pub(crate) surface: Vec<(NodeId, bf::SurfaceEntry)>,
    /// The chunks this build does not know, as they were read.
    pub(crate) chunks: Vec<bf::Chunk>,
    /// The file's nodes, in its order.
    pub(crate) nodes: Vec<NodeId>,
    /// What each of the file's meshes was, in its order.
    pub(crate) meshes: Vec<MeshWas>,
    /// The file as it was read, without the meshes leaves show.
    pub(crate) original: Option<Arc<bf::BreadFile>>,
}

/// What a mesh of the opened file was, so the save can tell where it went.
#[derive(Clone, Debug)]
pub(crate) enum MeshWas {
    /// The mesh a leaf showed: it goes where that leaf's mesh goes.
    Leaf(NodeId),
    /// A shared mesh resource's.
    Resource(MeshResourceId),
    /// One kept apart, as a hollow's original or a volume's mesh.
    Kept(Weak<IndexedMesh>),
    /// One nothing named.
    Unused,
}

impl PartialEq for MeshWas {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Leaf(a), Self::Leaf(b)) => a == b,
            (Self::Resource(a), Self::Resource(b)) => a == b,
            (Self::Kept(a), Self::Kept(b)) => Weak::ptr_eq(a, b),
            (Self::Unused, Self::Unused) => true,
            _ => false,
        }
    }
}

impl PartialEq for OtherPrograms {
    fn eq(&self, other: &Self) -> bool {
        self.program_data == other.program_data
            && self.volumes.len() == other.volumes.len()
            && self
                .volumes
                .iter()
                .zip(&other.volumes)
                .all(|(a, b)| a.0 == b.0 && Arc::ptr_eq(&a.1, &b.1) && a.2 == b.2)
            && self.surface == other.surface
            && self.chunks == other.chunks
            && self.nodes == other.nodes
            && self.meshes == other.meshes
            && match (&self.original, &other.original) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

// The entries hold no NaN a file could carry through a comparison: a volume's
// transform is read from a file that passed the crate's checks.
impl Eq for OtherPrograms {}

impl OtherPrograms {
    /// Whether the file held nothing of another program.
    pub fn is_empty(&self) -> bool {
        self.program_data.is_empty()
            && self.volumes.is_empty()
            && self.surface.is_empty()
            && self.chunks.is_empty()
    }

    /// How many entries of other programs ride with the scene, chunks this
    /// build does not know included.
    pub fn len(&self) -> usize {
        self.program_data.len() + self.volumes.len() + self.surface.len() + self.chunks.len()
    }
}

/// Whether `entry` is paint of another program than Breadslicer. Paint that
/// names no program was read from chunk version 1, which only Breadslicer
/// wrote: it is Breadslicer's.
pub(crate) fn is_others_paint(entry: &bf::SurfaceEntry) -> bool {
    entry
        .program
        .as_deref()
        .is_some_and(|p| p != bf::BREADSLICER)
}

/// `file` without the meshes leaves show: what the ownership check needs of
/// the original. The meshes a volume names stay, since they belong to its
/// program.
pub(crate) fn light_copy(file: &bf::BreadFile) -> bf::BreadFile {
    let kept: std::collections::HashSet<usize> = file.volumes.iter().map(|v| v.mesh).collect();
    let meshes = file
        .scene
        .meshes
        .iter()
        .enumerate()
        .map(|(i, mesh)| {
            if kept.contains(&i) {
                mesh.clone()
            } else {
                bf::Mesh {
                    meta: mesh.meta.clone(),
                    ..bf::Mesh::default()
                }
            }
        })
        .collect();
    bf::BreadFile {
        scene: bf::Scene {
            meta: file.scene.meta.clone(),
            meshes,
            mesh_resources: file.scene.mesh_resources.clone(),
            nodes: file.scene.nodes.clone(),
            subtrees: file.scene.subtrees.clone(),
            roots: file.scene.roots.clone(),
        },
        settings: file.settings.clone(),
        supports: file.supports.clone(),
        hollows: file.hollows.clone(),
        thumbnail: None,
        support_previews: file.support_previews.clone(),
        surface: file.surface.clone(),
        roles: file.roles.clone(),
        metadata: file.metadata.clone(),
        volumes: file.volumes.clone(),
        program_data: file.program_data.clone(),
        other_chunks: file.other_chunks.clone(),
    }
}
