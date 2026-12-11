/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

//! Typed errors for `sc-mesh-formats`.
//!
//! Adapters (CLI, GUI) absorb these into their own error currency at the
//! boundary; the library itself never depends on `anyhow`.
//!
//! Hierarchy:
//! - [`LoadMeshError`] aggregates every failure mode of the `load_mesh_from_*`
//!   entry points: I/O, size cap, format inference, per-format [`LoadStlError`]
//!   / [`LoadObjError`] / [`LoadThreeMfError`].
//! - [`WriteSceneError`] aggregates every failure mode of `write_scene`: I/O,
//!   filesystem atomic-write steps, empty-scene, the graph's [`SceneError`],
//!   and per-format [`WriteStlError`] / [`WriteObjError`] /
//!   [`WriteThreeMfError`].
//! - [`InferFileTypeError`] is also exposed standalone for callers that drive
//!   `infer_mesh_file_format_from_extension` directly.

use std::fmt;
use std::num::{ParseFloatError, ParseIntError};
use std::path::PathBuf;

use sc_3mf::error::{
    MalformedPartNameError, ModelParseError, ModelWriteError, PackageReadError, PackageWriteError,
};
use sc_mesh_core::IndexedMeshBuildError;
use sc_scene::{NodeId, SceneError};

pub use crate::crumb::LoadCrumbError;
use crate::filetypes::MeshFileType;

// --- top-level: load -------------------------------------------------

#[derive(Debug)]
pub enum LoadMeshError {
    Io(std::io::Error),
    FileTooLarge { actual_bytes: u64, limit_bytes: u64 },
    InferType(InferFileTypeError),
    UnsupportedFormat(MeshFileType),
    Stl(LoadStlError),
    Obj(LoadObjError),
    ThreeMf(LoadThreeMfError),
    Crumb(LoadCrumbError),
}

impl fmt::Display for LoadMeshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error while loading mesh: {e}"),
            Self::FileTooLarge {
                actual_bytes,
                limit_bytes,
            } => write!(
                f,
                "file is {actual_bytes} bytes, which exceeds the {limit_bytes} byte limit",
            ),
            Self::InferType(e) => write!(f, "{e}"),
            Self::UnsupportedFormat(kind) => write!(f, "Unsupported mesh file type: {kind:?}"),
            Self::Stl(e) => write!(f, "{e}"),
            Self::Obj(e) => write!(f, "{e}"),
            Self::ThreeMf(e) => write!(f, "{e}"),
            Self::Crumb(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LoadMeshError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::InferType(e) => Some(e),
            Self::Stl(e) => Some(e),
            Self::Obj(e) => Some(e),
            Self::ThreeMf(e) => Some(e),
            Self::Crumb(e) => Some(e),
            Self::FileTooLarge { .. } | Self::UnsupportedFormat(_) => None,
        }
    }
}

impl From<std::io::Error> for LoadMeshError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<InferFileTypeError> for LoadMeshError {
    fn from(e: InferFileTypeError) -> Self {
        Self::InferType(e)
    }
}

impl From<LoadStlError> for LoadMeshError {
    fn from(e: LoadStlError) -> Self {
        Self::Stl(e)
    }
}

impl From<LoadObjError> for LoadMeshError {
    fn from(e: LoadObjError) -> Self {
        Self::Obj(e)
    }
}

impl From<LoadCrumbError> for LoadMeshError {
    fn from(e: LoadCrumbError) -> Self {
        Self::Crumb(e)
    }
}

impl From<LoadThreeMfError> for LoadMeshError {
    fn from(e: LoadThreeMfError) -> Self {
        Self::ThreeMf(e)
    }
}

// --- top-level: write ------------------------------------------------

#[derive(Debug)]
pub enum WriteSceneError {
    Io(std::io::Error),
    EmptyScene,
    /// The scene expands to more leaf occurrences than the flatten path accepts
    /// (see `sc_scene::MAX_EXPANDED_LEAF_COUNT`). Mirrors the 3MF reader's
    /// load-side budget: referenced subtrees can multiply occurrences
    /// exponentially in the node count, so the writers bound the work before
    /// walking.
    LeafBudgetExceeded {
        limit: usize,
    },
    PathHasNoFileName(PathBuf),
    CreateTempFile {
        path: PathBuf,
        source: std::io::Error,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        source: std::io::Error,
    },
    Graph(SceneError),
    Stl(WriteStlError),
    Obj(WriteObjError),
    ThreeMf(WriteThreeMfError),
}

impl fmt::Display for WriteSceneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error while writing scene: {e}"),
            Self::EmptyScene => write!(f, "Cannot flatten an empty scene to a single mesh"),
            Self::LeafBudgetExceeded { limit } => {
                write!(f, "the scene expands to more than {limit} mesh placements")
            }
            Self::PathHasNoFileName(p) => {
                write!(f, "Target path {} has no file name", p.display())
            }
            Self::CreateTempFile { path, source } => {
                write!(f, "Failed to create temp file {}: {source}", path.display())
            }
            Self::Rename { from, to, source } => write!(
                f,
                "Failed to rename {} to {}: {source}",
                from.display(),
                to.display(),
            ),
            Self::Graph(e) => write!(f, "{e}"),
            Self::Stl(e) => write!(f, "{e}"),
            Self::Obj(e) => write!(f, "{e}"),
            Self::ThreeMf(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WriteSceneError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::CreateTempFile { source, .. } | Self::Rename { source, .. } => Some(source),
            Self::Graph(e) => Some(e),
            Self::Stl(e) => Some(e),
            Self::Obj(e) => Some(e),
            Self::ThreeMf(e) => Some(e),
            Self::EmptyScene | Self::PathHasNoFileName(_) | Self::LeafBudgetExceeded { .. } => None,
        }
    }
}

impl From<std::io::Error> for WriteSceneError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<SceneError> for WriteSceneError {
    fn from(e: SceneError) -> Self {
        Self::Graph(e)
    }
}

impl From<WriteStlError> for WriteSceneError {
    fn from(e: WriteStlError) -> Self {
        Self::Stl(e)
    }
}

impl From<WriteObjError> for WriteSceneError {
    fn from(e: WriteObjError) -> Self {
        Self::Obj(e)
    }
}

impl From<WriteThreeMfError> for WriteSceneError {
    fn from(e: WriteThreeMfError) -> Self {
        Self::ThreeMf(e)
    }
}

// --- file-type inference ---------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InferFileTypeError {
    UnknownExtension { path: PathBuf },
}

impl fmt::Display for InferFileTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownExtension { path } => write!(
                f,
                "Unable to infer file format from filename extension for \"{}\"",
                path.display(),
            ),
        }
    }
}

impl std::error::Error for InferFileTypeError {}

// --- per-format: STL load --------------------------------------------

#[derive(Debug)]
pub enum LoadStlError {
    Io(std::io::Error),
    Truncated {
        what: &'static str,
    },
    DeclaredTriangleCountExceedsCap {
        declared: usize,
        cap: usize,
    },
    AsciiHeaderMissing,
    AsciiEmptyInput,
    AsciiInvalidFacetHeader {
        tokens: Vec<String>,
    },
    AsciiInvalidVertexLine {
        tokens: Vec<String>,
    },
    AsciiUnexpected {
        expected: &'static str,
        got: Vec<String>,
    },
    AsciiEofWhileExpecting {
        what: &'static str,
    },
    InvalidFloat {
        token: String,
        source: ParseFloatError,
    },
    NonFiniteFloat {
        what: &'static str,
        value: f32,
    },
    IndexedMeshBuild(IndexedMeshBuildError),
}

impl fmt::Display for LoadStlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "STL I/O error: {e}"),
            Self::Truncated { what } => write!(
                f,
                "The STL file is truncated or malformed: it ended before {what} could be read",
            ),
            Self::DeclaredTriangleCountExceedsCap { declared, cap } => write!(
                f,
                "declared triangle count {declared} exceeds the {cap} maximum supported by this reader",
            ),
            Self::AsciiHeaderMissing => {
                write!(f, "Ascii STL does not start with the \"solid\" keyword")
            }
            Self::AsciiEmptyInput => write!(f, "File seems to be empty"),
            Self::AsciiInvalidFacetHeader { tokens } => {
                write!(f, "invalid facet header: {tokens:?}")
            }
            Self::AsciiInvalidVertexLine { tokens } => {
                write!(f, "Expected vertex f32 f32 f32, got {tokens:?}")
            }
            Self::AsciiUnexpected { expected, got } => {
                write!(f, "expected {expected:?}, got {got:?}")
            }
            Self::AsciiEofWhileExpecting { what } => {
                write!(f, "EOF while expecting {what}")
            }
            Self::InvalidFloat { token, source } => {
                write!(f, "invalid float '{token}': {source}")
            }
            Self::NonFiniteFloat { what, value } => write!(
                f,
                "expected finite f32 for {what}, got {value} which is {:?}",
                value.classify(),
            ),
            Self::IndexedMeshBuild(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LoadStlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::InvalidFloat { source, .. } => Some(source),
            Self::IndexedMeshBuild(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for LoadStlError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<IndexedMeshBuildError> for LoadStlError {
    fn from(e: IndexedMeshBuildError) -> Self {
        Self::IndexedMeshBuild(e)
    }
}

// --- per-format: OBJ load --------------------------------------------

#[derive(Debug)]
pub enum LoadObjError {
    Io(std::io::Error),
    InvalidFloat {
        line: usize,
        token: String,
        source: ParseFloatError,
    },
    NonFiniteFloat {
        line: usize,
        value: f32,
    },
    VertexCoordCountInvalid {
        line: usize,
        got: usize,
    },
    VertexWZero {
        line: usize,
    },
    VertexCountExceedsLimit {
        line: usize,
        limit: usize,
    },
    ObjectCountExceedsLimit {
        line: usize,
        limit: usize,
    },
    OutOfMemoryVertices {
        line: usize,
    },
    OutOfMemoryFaces {
        line: usize,
    },
    FaceTooFewVertices {
        line: usize,
        got: usize,
    },
    FaceExceedsTokenLimit {
        line: usize,
        limit: usize,
    },
    FaceIndexZero {
        line: usize,
    },
    InvalidFaceIndex {
        line: usize,
        token: String,
        source: ParseIntError,
    },
    NegativeFaceIndexOutOfRange {
        line: usize,
        index: i64,
    },
    FaceIndexOutOfRange {
        line: usize,
        index: i64,
        vertex_count: usize,
    },
    UnrecognizedDirective {
        line: usize,
        directive: String,
    },
    IndexedMeshBuild(IndexedMeshBuildError),
}

impl fmt::Display for LoadObjError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "OBJ I/O error: {e}"),
            Self::InvalidFloat {
                line,
                token,
                source,
            } => write!(f, "line {line}: invalid float '{token}': {source}"),
            Self::NonFiniteFloat { line, value } => {
                write!(f, "line {line}: expected finite float, got {value}")
            }
            Self::VertexCoordCountInvalid { line, got } => write!(
                f,
                "line {line}: vertex requires 3 or 4 coordinates, got {got}",
            ),
            Self::VertexWZero { line } => {
                write!(f, "line {line}: vertex w coordinate must not be zero")
            }
            Self::VertexCountExceedsLimit { line, limit } => {
                write!(f, "line {line}: file declares more than {limit} vertices",)
            }
            Self::ObjectCountExceedsLimit { line, limit } => {
                write!(f, "line {line}: file declares more than {limit} objects",)
            }
            Self::OutOfMemoryVertices { line } => {
                write!(f, "line {line}: out of memory while parsing OBJ vertices")
            }
            Self::OutOfMemoryFaces { line } => write!(
                f,
                "line {line}: out of memory while expanding face into triangles",
            ),
            Self::FaceTooFewVertices { line, got } => write!(
                f,
                "line {line}: face requires at least 3 vertices, got {got}",
            ),
            Self::FaceExceedsTokenLimit { line, limit } => {
                write!(f, "line {line}: face exceeds the {limit}-vertex limit")
            }
            Self::FaceIndexZero { line } => {
                write!(f, "line {line}: face index must not be zero")
            }
            Self::InvalidFaceIndex {
                line,
                token,
                source,
            } => write!(f, "line {line}: invalid face index '{token}': {source}"),
            Self::NegativeFaceIndexOutOfRange { line, index } => {
                write!(f, "line {line}: negative face index {index} out of range")
            }
            Self::FaceIndexOutOfRange {
                line,
                index,
                vertex_count,
            } => {
                if *index < 0 {
                    write!(
                        f,
                        "line {line}: negative index {index} out of range (only {vertex_count} vertices defined)",
                    )
                } else {
                    write!(
                        f,
                        "line {line}: vertex index {index} out of range (only {vertex_count} vertices defined)",
                    )
                }
            }
            Self::UnrecognizedDirective { line, directive } => {
                write!(f, "line {line}: unrecognized directive '{directive}'")
            }
            Self::IndexedMeshBuild(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LoadObjError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::InvalidFloat { source, .. } => Some(source),
            Self::InvalidFaceIndex { source, .. } => Some(source),
            Self::IndexedMeshBuild(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for LoadObjError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<IndexedMeshBuildError> for LoadObjError {
    fn from(e: IndexedMeshBuildError) -> Self {
        Self::IndexedMeshBuild(e)
    }
}

// --- per-format: 3MF load --------------------------------------------

#[derive(Debug)]
pub enum LoadThreeMfError {
    /// The OPC container could not be read (ZIP damage, missing content types,
    /// missing or dangling start-part relationship).
    Package(PackageReadError),
    /// The 3D Model part's XML violates the core specification.
    Model(ModelParseError),
    /// The start-part relationship points at a part whose declared content type
    /// is not the 3D Model type.
    StartPartNotAModel { content_type: String },
    /// A production-extension `p:path` names a part that is not in the
    /// package.
    ReferencedPartNotFound { path: String },
    /// A production-extension `p:path` names a part whose declared content
    /// type is not the 3D Model type.
    ReferencedPartNotAModel { path: String, content_type: String },
    /// The model part that a production-extension `p:path` names violates the
    /// core specification, or lacks the object referenced from the start part.
    ReferencedModel {
        path: String,
        source: ModelParseError,
    },
    /// The model part that a production-extension `p:path` names uses
    /// `p:path` itself, which the extension allows only in the start part.
    NestedProductionPath { path: String },
    /// A vertex coordinate overflowed to infinity when the millimetre-scaled
    /// f64 value was downcast to f32.
    NonFiniteVertex { object_id: u32 },
    /// Component expansion produced more leaves than the reader accepts (see
    /// `crate::threemf::MAX_EXPANDED_LEAF_COUNT`).
    LeafBudgetExceeded { limit: usize },
    /// Component objects nest deeper than the reader accepts (see
    /// `crate::threemf::MAX_COMPONENT_DEPTH`).
    ComponentDepthExceeded { limit: usize },
    /// An object in the build is marked `s:meshresolution="lowres"`: its mesh
    /// is a decimated stand-in and the real shape lives in the slice data,
    /// which this loader does not consume yet. Loading the stand-in as the
    /// model would misrepresent the geometry, so the file is refused.
    LowresMeshUnsupported { object_id: u32 },
}

impl fmt::Display for LoadThreeMfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Package(e) => write!(f, "3MF package error: {e}"),
            Self::Model(e) => write!(f, "3MF model error: {e}"),
            Self::StartPartNotAModel { content_type } => write!(
                f,
                "the package's start part declares content type \"{content_type}\", not a 3D Model",
            ),
            Self::ReferencedPartNotFound { path } => {
                write!(
                    f,
                    "the model references part \"{path}\", which the package lacks"
                )
            }
            Self::ReferencedPartNotAModel { path, content_type } => write!(
                f,
                "the model references part \"{path}\", which declares content type \"{content_type}\", not a 3D Model",
            ),
            Self::ReferencedModel { path, source } => {
                write!(f, "3MF model error in part \"{path}\": {source}")
            }
            Self::NestedProductionPath { path } => write!(
                f,
                "part \"{path}\" references another part with p:path, which only the start part may do",
            ),
            Self::NonFiniteVertex { object_id } => write!(
                f,
                "object {object_id} has a vertex coordinate too large for 32-bit floats after unit conversion",
            ),
            Self::LeafBudgetExceeded { limit } => {
                write!(f, "the build expands to more than {limit} mesh placements",)
            }
            Self::ComponentDepthExceeded { limit } => {
                write!(f, "component objects nest deeper than {limit} levels",)
            }
            Self::LowresMeshUnsupported { object_id } => write!(
                f,
                "object {object_id} carries a low-resolution stand-in mesh; loading sliced 3MF geometry is not supported yet",
            ),
        }
    }
}

impl std::error::Error for LoadThreeMfError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Package(e) => Some(e),
            Self::Model(e) => Some(e),
            Self::ReferencedModel { source, .. } => Some(source),
            Self::StartPartNotAModel { .. }
            | Self::ReferencedPartNotFound { .. }
            | Self::ReferencedPartNotAModel { .. }
            | Self::NestedProductionPath { .. }
            | Self::NonFiniteVertex { .. }
            | Self::LeafBudgetExceeded { .. }
            | Self::ComponentDepthExceeded { .. }
            | Self::LowresMeshUnsupported { .. } => None,
        }
    }
}

impl From<PackageReadError> for LoadThreeMfError {
    fn from(e: PackageReadError) -> Self {
        Self::Package(e)
    }
}

impl From<ModelParseError> for LoadThreeMfError {
    fn from(e: ModelParseError) -> Self {
        Self::Model(e)
    }
}

// --- per-format: STL write -------------------------------------------

#[derive(Debug)]
pub enum WriteStlError {
    Io(std::io::Error),
    FaceCountExceedsU32 { count: usize },
}

impl fmt::Display for WriteStlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "STL writer I/O error: {e}"),
            Self::FaceCountExceedsU32 { count } => {
                write!(f, "binary STL writer: face count {count} exceeds u32::MAX",)
            }
        }
    }
}

impl std::error::Error for WriteStlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::FaceCountExceedsU32 { .. } => None,
        }
    }
}

impl From<std::io::Error> for WriteStlError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

// --- per-format: OBJ write -------------------------------------------

#[derive(Debug)]
pub enum WriteObjError {
    Io(std::io::Error),
    Graph(SceneError),
    /// The scene expands to more leaf occurrences than the writer accepts (see
    /// `sc_scene::MAX_EXPANDED_LEAF_COUNT`). Mirrors the 3MF reader's load-side
    /// budget: referenced subtrees can multiply occurrences exponentially in
    /// the node count, so the writer bounds the work before walking.
    LeafBudgetExceeded {
        limit: usize,
    },
    FaceIndexOverflow {
        local: u32,
        offset: u32,
    },
    VertexCountExceedsU32 {
        vertex_count: usize,
    },
    VertexOffsetOverflow {
        offset: u32,
        added: u32,
    },
}

impl fmt::Display for WriteObjError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "OBJ writer I/O error: {e}"),
            Self::Graph(e) => write!(f, "OBJ writer: {e}"),
            Self::LeafBudgetExceeded { limit } => write!(
                f,
                "OBJ writer: the scene expands to more than {limit} mesh placements",
            ),
            Self::FaceIndexOverflow { local, offset } => write!(
                f,
                "OBJ writer: face vertex index overflow (local={local}, offset={offset})",
            ),
            Self::VertexCountExceedsU32 { vertex_count } => write!(
                f,
                "OBJ writer: mesh has {vertex_count} vertices, exceeds u32::MAX",
            ),
            Self::VertexOffsetOverflow { offset, added } => write!(
                f,
                "OBJ writer: cumulative vertex offset overflows u32 (offset={offset}, +{added})",
            ),
        }
    }
}

impl std::error::Error for WriteObjError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Graph(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for WriteObjError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<SceneError> for WriteObjError {
    fn from(e: SceneError) -> Self {
        Self::Graph(e)
    }
}

// --- per-format: 3MF write -------------------------------------------

#[derive(Debug)]
pub enum WriteThreeMfError {
    /// The OPC container could not be serialized.
    Package(PackageWriteError),
    /// The model XML could not be serialized.
    Model(ModelWriteError),
    /// Copying the buffered package to the caller's writer failed.
    Io(std::io::Error),
    /// A graph accessor failed while walking the scene.
    Graph(SceneError),
    /// The scene contains a CSG node. 3MF has no CSG concept, and exporting the
    /// operands as plain objects would misrepresent the geometry the user sees.
    CsgUnrepresentable { node_id: NodeId },
    /// A mesh object has more declared facet normals than the u32 count field
    /// of their package part can hold.
    FacetCountExceedsU32 { object_id: u32, count: usize },
    /// A part name built from an object id is not a valid part name. A decimal
    /// id keeps the name valid, so only a change of how the name is built
    /// produces it.
    MalformedPartName {
        name: String,
        source: MalformedPartNameError,
    },
}

impl fmt::Display for WriteThreeMfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Package(e) => write!(f, "3MF writer: {e}"),
            Self::Model(e) => write!(f, "3MF writer: {e}"),
            Self::Io(e) => write!(f, "3MF writer I/O error: {e}"),
            Self::Graph(e) => write!(f, "3MF writer: {e}"),
            Self::CsgUnrepresentable { node_id } => write!(
                f,
                "3MF writer: node {} is a CSG operation, which 3MF cannot represent",
                node_id.get(),
            ),
            Self::FacetCountExceedsU32 { object_id, count } => write!(
                f,
                "3MF writer: object {object_id} has {count} declared facet normals, more than \
                 the {} a declared-facet-normals part can hold",
                u32::MAX,
            ),
            Self::MalformedPartName { name, source } => {
                write!(
                    f,
                    "3MF writer: \"{name}\" is not a valid part name: {source}"
                )
            }
        }
    }
}

impl std::error::Error for WriteThreeMfError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Package(e) => Some(e),
            Self::Model(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Graph(e) => Some(e),
            Self::MalformedPartName { source, .. } => Some(source),
            Self::CsgUnrepresentable { .. } | Self::FacetCountExceedsU32 { .. } => None,
        }
    }
}

impl From<PackageWriteError> for WriteThreeMfError {
    fn from(e: PackageWriteError) -> Self {
        Self::Package(e)
    }
}

impl From<ModelWriteError> for WriteThreeMfError {
    fn from(e: ModelWriteError) -> Self {
        Self::Model(e)
    }
}

impl From<std::io::Error> for WriteThreeMfError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<SceneError> for WriteThreeMfError {
    fn from(e: SceneError) -> Self {
        Self::Graph(e)
    }
}
