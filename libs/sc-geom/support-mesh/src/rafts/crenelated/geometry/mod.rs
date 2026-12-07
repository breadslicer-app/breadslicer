// Derived from DragonFruit (Open Resin Alliance and contributors, AGPL-3.0-or-later,
// https://github.com/Open-Resin-Alliance/DragonFruit):
// `src/supports/Rafts/Crenelated/geometry/`. See this crate's NOTICE.

//! The shapes a raft is drawn from: its outline, plate, wall and beams.

pub mod compute_raft_footprint;
pub mod generate_unioned_line_raft_mesh;
pub mod line_raft_graph;
pub mod model_plate_footprint;
pub mod polygon_set_2d;
pub mod raft_body;
pub mod raft_meshes;
pub mod raft_shapes;
pub mod robust_wall;
