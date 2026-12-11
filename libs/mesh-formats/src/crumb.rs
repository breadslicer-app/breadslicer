/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! Reads `.crumb` files: the lossy sibling of `.bread`, a mesh rounded to a
//! grid of `2^step` mm and stored as integers (bread-format's crumb draft,
//! not frozen yet).
//!
//! Each `PART` chunk is one model with its name; every other chunk (a
//! thumbnail, metadata, supports) is skipped for now. Ported from the
//! format's reference reader; on top of it, a part's data is decompressed
//! as a stream with a cap, never trusted to the length the file declares.

use std::fmt;
use std::io::{Read, Seek};
use std::sync::Arc;

use sc_mesh_core::transform::Transform3D;
use sc_mesh_core::{IndexedMesh, IndexedTriangle, MeshMetadata, Vertex};
use sc_scene::Scene;
use sc_scene::node::LeafPayload;

use crate::MAX_MESH_ELEMENT_COUNT;

#[cfg(test)]
mod tests;

/// The file's first bytes.
pub const MAGIC: [u8; 8] = *b"CRUMB\0\r\n";
/// Grid coordinates stay within this, either side of zero.
const LIMIT: i64 = 1 << 24;
const NONE: u32 = u32::MAX;
/// The most a part's data may hold once decompressed.
const MAX_PART_BYTES: u64 = 1 << 31;
/// Bytes before each chunk's data: tag, version, both lengths, CRC.
const CHUNK_HEAD: usize = 26;

/// Why a `.crumb` file did not open.
#[derive(Debug)]
pub enum LoadCrumbError {
    Io(std::io::Error),
    /// The bytes are not a `.crumb` this build reads.
    Malformed(&'static str),
}

impl fmt::Display for LoadCrumbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error while reading the .crumb file: {e}"),
            Self::Malformed(why) => write!(f, "not a readable .crumb file: {why}"),
        }
    }
}

impl std::error::Error for LoadCrumbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Malformed(_) => None,
        }
    }
}

type Result<T> = std::result::Result<T, LoadCrumbError>;

fn bad<T>(why: &'static str) -> Result<T> {
    Err(LoadCrumbError::Malformed(why))
}

/// One part of a `.crumb`: a mesh on its grid.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub name: Option<String>,
    /// The grid's pitch is `2^step` mm.
    pub step: i8,
    pub coords: Vec<[i32; 3]>,
    pub triangles: Vec<[u32; 3]>,
}

impl Part {
    /// The vertices in mm.
    pub fn positions(&self) -> Vec<[f32; 3]> {
        let s = 2f64.powi(i32::from(self.step));
        self.coords
            .iter()
            .map(|c| c.map(|x| (f64::from(x) * s) as f32))
            .collect()
    }
}

/// The scene of a `.crumb` read from `reader`: one leaf per part, under one
/// root group.
pub fn read_crumb<R: Read + Seek>(reader: &mut R) -> Result<Scene> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(LoadCrumbError::Io)?;
    let parts = read_parts(&bytes)?;
    let mut graph = Scene::new();
    let root = graph.add_group(None, Transform3D::Identity);
    graph
        .add_root(root)
        .expect("freshly allocated group is not yet a root");
    for part in parts {
        let vertices = part.positions().into_iter().map(Vertex::new).collect();
        let faces = part
            .triangles
            .iter()
            .map(|t| IndexedTriangle::from_raw_indices(*t))
            .collect();
        let meta = part.name.map(|name| MeshMetadata {
            name: Some(name),
            ..Default::default()
        });
        let leaf = graph
            .add_leaf(
                None,
                Transform3D::Identity,
                LeafPayload::Mesh(Arc::new(IndexedMesh::new(meta, vertices, faces))),
            )
            .expect("inline-mesh leaf payload cannot fail construction");
        graph
            .add_child(root, leaf)
            .expect("freshly allocated leaf has no parent and is not a root");
    }
    Ok(graph)
}

/// Every part of the `.crumb` file `bytes`, in file order.
pub fn read_parts(bytes: &[u8]) -> Result<Vec<Part>> {
    if bytes.len() < 10 || bytes[..8] != MAGIC {
        return bad("it does not start as a .crumb file does");
    }
    if u16::from_le_bytes([bytes[8], bytes[9]]) != 1 {
        return bad("its container version is not 1");
    }
    let mut at = 10;
    let mut parts = Vec::new();
    while at < bytes.len() {
        let Some(head) = bytes.get(at..at + CHUNK_HEAD) else {
            return bad("it ends inside a chunk");
        };
        let tag = &head[0..4];
        let version = u16::from_le_bytes([head[4], head[5]]);
        let raw_len = u64::from_le_bytes(head[6..14].try_into().expect("8 bytes"));
        let stored_len = u64::from_le_bytes(head[14..22].try_into().expect("8 bytes"));
        let crc = u32::from_le_bytes(head[22..26].try_into().expect("4 bytes"));
        let Some(stored) = usize::try_from(stored_len)
            .ok()
            .and_then(|n| bytes.get(at + CHUNK_HEAD..(at + CHUNK_HEAD).checked_add(n)?))
        else {
            return bad("it ends inside a chunk");
        };
        if crc32fast::hash(stored) != crc {
            return bad("a chunk's CRC does not match");
        }
        at += CHUNK_HEAD + stored.len();
        if tag == b"PART" {
            if version != 1 {
                return bad("a part has a version this build does not read");
            }
            parts.push(decode_part(&decompress(stored, raw_len)?)?);
        }
    }
    Ok(parts)
}

/// `stored` decompressed, as a stream that stops past `raw_len`: a file
/// cannot make it allocate more than it holds.
fn decompress(stored: &[u8], raw_len: u64) -> Result<Vec<u8>> {
    if raw_len > MAX_PART_BYTES {
        return bad("a part is larger than this build reads");
    }
    let decoder = zstd::stream::read::Decoder::with_buffer(stored).map_err(LoadCrumbError::Io)?;
    let mut out = Vec::new();
    decoder
        .take(raw_len + 1)
        .read_to_end(&mut out)
        .map_err(|_| LoadCrumbError::Malformed("a part's data does not decompress"))?;
    if out.len() as u64 != raw_len {
        return bad("a part's data is not the length it declares");
    }
    Ok(out)
}

// ------------------------------------------------------------------ bits

struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn get(&mut self, bits: u32) -> Option<u32> {
        let mut value = 0u32;
        for i in 0..bits {
            let byte = *self.bytes.get((self.pos + i as usize) >> 3)?;
            value |= u32::from((byte >> ((self.pos + i as usize) & 7)) & 1) << i;
        }
        self.pos += bits as usize;
        Some(value)
    }

    /// Every byte read, and the last one's unread bits zero.
    fn done(&self) -> bool {
        let used = self.pos.div_ceil(8);
        used == self.bytes.len()
            && (self.pos & 7 == 0 || self.bytes[used - 1] >> (self.pos & 7) == 0)
    }
}

// ------------------------------------------------------------------ rANS (as .bread 6.9)

const PROB_BITS: u32 = 12;
const PROB_TOTAL: u32 = 1 << PROB_BITS;
const RANS_LOW: u32 = 1 << 23;
const TOP_BITS: u32 = 2;
const SYMBOLS: usize = 33 << TOP_BITS;
const BUCKETS: usize = 34;
const CONTEXTS: usize = 3 * BUCKETS;

fn bit_length(r: u32) -> u32 {
    u32::BITS - r.leading_zeros()
}

fn context(comp: usize, current: &[u32; 3], previous: &[u32; 3]) -> usize {
    let bucket = match comp {
        0 => previous.iter().map(|&r| bit_length(r)).max().unwrap_or(0),
        1 => bit_length(current[0]),
        _ => (bit_length(current[0]) + bit_length(current[1])).div_ceil(2),
    };
    comp * BUCKETS + bucket as usize
}

fn residual(symbol: u32, raw: &mut BitReader<'_>) -> Option<u32> {
    let length = symbol >> TOP_BITS;
    let high = symbol & ((1 << TOP_BITS) - 1);
    if length <= 1 {
        return (high == 0).then_some(length);
    }
    let low = length - 1;
    let top = low.min(TOP_BITS);
    if high & ((1 << (TOP_BITS - top)) - 1) != 0 {
        return None;
    }
    let raw_bits = low - top;
    Some((1 << low) | ((high >> (TOP_BITS - top)) << raw_bits) | raw.get(raw_bits)?)
}

struct Table {
    freq: Vec<u32>,
    cum: Vec<u32>,
    slots: Vec<u16>,
}

fn table(freq: Vec<u32>) -> Table {
    let mut cum = vec![0u32; freq.len() + 1];
    for s in 0..freq.len() {
        cum[s + 1] = cum[s] + freq[s];
    }
    let mut slots = vec![0u16; PROB_TOTAL as usize];
    for s in 0..freq.len() {
        slots[cum[s] as usize..cum[s + 1] as usize].fill(s as u16);
    }
    Table { freq, cum, slots }
}

fn decode_rans(
    tables: &[u8],
    stream: &[u8],
    raw: &[u8],
    vertex_count: usize,
) -> Option<Vec<[u32; 3]>> {
    let mut bits = BitReader::new(tables);
    let mut parsed: Vec<Option<Table>> = Vec::with_capacity(CONTEXTS);
    for _ in 0..CONTEXTS {
        if bits.get(1)? == 0 {
            parsed.push(None);
            continue;
        }
        let mut freq = Vec::with_capacity(SYMBOLS);
        for _ in 0..SYMBOLS {
            freq.push(if bits.get(1)? == 0 {
                0
            } else {
                bits.get(PROB_BITS)? + 1
            });
        }
        if freq.iter().sum::<u32>() != PROB_TOTAL {
            return None;
        }
        parsed.push(Some(table(freq)));
    }
    if !bits.done() {
        return None;
    }
    let (head, mut rest) = stream.split_first_chunk::<4>()?;
    let mut x = u64::from(u32::from_be_bytes(*head));
    let mut raw = BitReader::new(raw);
    let mut out = Vec::with_capacity(vertex_count);
    let mut previous = [0u32; 3];
    for _ in 0..vertex_count {
        let mut r = [0u32; 3];
        for comp in 0..3 {
            let t = parsed[context(comp, &r, &previous)].as_ref()?;
            let slot = (x & u64::from(PROB_TOTAL - 1)) as u32;
            let s = usize::from(t.slots[slot as usize]);
            x = u64::from(t.freq[s]) * (x >> PROB_BITS) + u64::from(slot - t.cum[s]);
            while x < u64::from(RANS_LOW) {
                let (&byte, next) = rest.split_first()?;
                x = (x << 8) | u64::from(byte);
                rest = next;
            }
            r[comp] = residual(s as u32, &mut raw)?;
        }
        out.push(r);
        previous = r;
    }
    (x == u64::from(RANS_LOW) && rest.is_empty() && raw.done()).then_some(out)
}

// ------------------------------------------------------------------ prediction (spec 5.3)

struct Topology {
    /// Where each vertex's triangles start in `around`.
    start: Vec<u32>,
    around: Vec<u32>,
    /// Per corner, the triangle across the edge it faces, or `NONE`.
    across: Vec<u32>,
}

fn topology(triangles: &[[u32; 3]], n: usize) -> Topology {
    let mut start = vec![0u32; n + 1];
    for t in triangles {
        for &v in t {
            start[v as usize + 1] += 1;
        }
    }
    for v in 0..n {
        start[v + 1] += start[v];
    }
    let mut fill = start.clone();
    let mut around = vec![0u32; start[n] as usize];
    for (i, t) in triangles.iter().enumerate() {
        for &v in t {
            around[fill[v as usize] as usize] = i as u32;
            fill[v as usize] += 1;
        }
    }
    let mut edge_start = vec![0u32; n + 1];
    for t in triangles {
        for k in 0..3 {
            edge_start[t[(k + 1) % 3].min(t[(k + 2) % 3]) as usize + 1] += 1;
        }
    }
    for v in 0..n {
        edge_start[v + 1] += edge_start[v];
    }
    let mut fill = edge_start.clone();
    let mut edges = vec![0u64; 3 * triangles.len()];
    for (i, t) in triangles.iter().enumerate() {
        for k in 0..3 {
            let (a, b) = (t[(k + 1) % 3], t[(k + 2) % 3]);
            let slot = &mut fill[a.min(b) as usize];
            edges[*slot as usize] = (u64::from(a.max(b)) << 32) | (3 * i + k) as u64;
            *slot += 1;
        }
    }
    let mut across = vec![NONE; 3 * triangles.len()];
    for v in 0..n {
        let list = &mut edges[edge_start[v] as usize..edge_start[v + 1] as usize];
        list.sort_unstable();
        for group in list.chunk_by(|x, y| x >> 32 == y >> 32) {
            let tri = |e: &u64| (*e as u32) / 3;
            let first = tri(&group[0]);
            let second = group.iter().map(tri).find(|&t| t != first).unwrap_or(NONE);
            for e in group {
                let t = tri(e);
                across[*e as u32 as usize] = if t == first { second } else { first };
            }
        }
    }
    Topology {
        start,
        around,
        across,
    }
}

fn predict(v: u32, tris: &[[u32; 3]], topo: &Topology, coords: &[[i32; 3]]) -> [i64; 3] {
    let at = |i: u32| coords[i as usize].map(i64::from);
    let (mut para, mut np) = ([0i64; 3], 0i64);
    let (mut mid, mut nm) = ([0i64; 3], 0i64);
    let (mut near, mut nn) = ([0i64; 3], 0i64);
    for &t in &topo.around[topo.start[v as usize] as usize..topo.start[v as usize + 1] as usize] {
        let tri = tris[t as usize];
        let Some(k) = tri.iter().position(|&c| c == v) else {
            continue;
        };
        let (a, b) = (tri[(k + 1) % 3], tri[(k + 2) % 3]);
        let (ka, kb) = (a < v, b < v);
        if ka {
            let p = at(a);
            (0..3).for_each(|i| near[i] += p[i]);
            nn += 1;
        }
        if kb {
            let p = at(b);
            (0..3).for_each(|i| near[i] += p[i]);
            nn += 1;
        }
        if ka && kb {
            let (pa, pb) = (at(a), at(b));
            (0..3).for_each(|i| mid[i] += pa[i] + pb[i]);
            nm += 2;
            let other = topo.across[3 * t as usize + k];
            if other != NONE
                && let Some(c) = tris[other as usize].into_iter().find(|&c| c != a && c != b)
                && c < v
            {
                let pc = at(c);
                (0..3).for_each(|i| para[i] += pa[i] + pb[i] - pc[i]);
                np += 1;
            }
        }
    }
    let (sum, n) = if np > 0 {
        (para, np)
    } else if nm > 0 {
        (mid, nm)
    } else if nn > 0 {
        (near, nn)
    } else if v > 0 {
        (at(v - 1), 1)
    } else {
        ([0; 3], 1)
    };
    sum.map(|s| (2 * s + n).div_euclid(2 * n))
}

fn unzigzag(r: u32) -> i64 {
    i64::from(((r >> 1) as i32) ^ -((r & 1) as i32))
}

// ------------------------------------------------------------------ the part

struct In<'a> {
    b: &'a [u8],
}

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.b.len() < n {
            return bad("a part's data ends early");
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Ok(h)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

fn decode_part(payload: &[u8]) -> Result<Part> {
    let mut r = In { b: payload };
    let name = match r.u8()? {
        0 => None,
        1 => Some(
            String::from_utf8(r.bytes()?.to_vec())
                .map_err(|_| LoadCrumbError::Malformed("a part's name is not UTF-8"))?,
        ),
        _ => return bad("a part's name flag is neither 0 nor 1"),
    };
    let step = r.u8()? as i8;
    if !(-16..=0).contains(&step) {
        return bad("a part's grid step is out of range");
    }
    let nv = r.u32()? as usize;
    let nt = r.u32()? as usize;
    if nv > 3 * nt {
        return bad("a part has more vertices than three per triangle");
    }
    if nt > MAX_MESH_ELEMENT_COUNT {
        return bad("a part has more triangles than this build reads");
    }
    let index = r.bytes()?;
    let tables = r.bytes()?;
    let stream = r.bytes()?;
    let raw = r.bytes()?;
    if !r.b.is_empty() {
        return bad("a part has bytes after its last field");
    }
    if index.first() != Some(&0xe1) || index.len() < 17 || nt > index.len() - 17 {
        return bad("a part's triangle list is malformed");
    }
    let flat: Vec<u32> = meshopt::decode_index_buffer(index, 3 * nt)
        .map_err(|_| LoadCrumbError::Malformed("a part's triangle list does not decode"))?;
    let triangles: Vec<[u32; 3]> = flat.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect();
    let mut used = vec![false; nv];
    for t in &triangles {
        if t.iter().any(|&i| i as usize >= nv) {
            return bad("a triangle names a vertex the part does not have");
        }
        if t[0] == t[1] || t[1] == t[2] || t[0] == t[2] {
            return bad("a triangle has two corners on one vertex");
        }
        t.iter().for_each(|&i| used[i as usize] = true);
    }
    if used.iter().any(|&u| !u) {
        return bad("a vertex no triangle uses");
    }
    let Some(res) = decode_rans(tables, stream, raw, nv) else {
        return bad("a part's coordinates do not decode");
    };
    let topo = topology(&triangles, nv);
    let mut coords = vec![[0i32; 3]; nv];
    for v in 0..nv {
        let p = predict(v as u32, &triangles, &topo, &coords);
        for i in 0..3 {
            let x = p[i] + unzigzag(res[v][i]);
            if x.abs() > LIMIT {
                return bad("a coordinate is outside the grid's range");
            }
            coords[v][i] = x as i32;
        }
    }
    Ok(Part {
        name,
        step,
        coords,
        triangles,
    })
}
