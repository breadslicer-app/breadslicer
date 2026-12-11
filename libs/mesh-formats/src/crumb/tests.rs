/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! The reader against files a writer makes here (the format's reference
//! writer, ported for the tests), against broken files, and against the
//! format's own samples when they are at hand.

use std::io::Cursor;

use sc_scene::node::{LeafPayload, NodeKind};

use super::*;
use crate::filetypes::MeshFileType;
use crate::loader::load_mesh_from_reader;

// ------------------------------------------------------------------ a writer

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    acc: u64,
    count: u32,
}

impl BitWriter {
    fn put(&mut self, value: u32, bits: u32) {
        if bits == 0 {
            return;
        }
        self.acc |= (u64::from(value) & ((1u64 << bits) - 1)) << self.count;
        self.count += bits;
        while self.count >= 8 {
            self.bytes.push(self.acc as u8);
            self.acc >>= 8;
            self.count -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.bytes.push(self.acc as u8);
        }
        self.bytes
    }
}

fn symbol(r: u32) -> (u32, u32, u32) {
    let length = bit_length(r);
    if length <= 1 {
        return (length << TOP_BITS, 0, 0);
    }
    let low = length - 1;
    let top = low.min(TOP_BITS);
    let raw_bits = low - top;
    let high = ((r >> raw_bits) & ((1 << top) - 1)) << (TOP_BITS - top);
    let raw = r & ((1u64 << raw_bits) - 1) as u32;
    ((length << TOP_BITS) | high, raw, raw_bits)
}

fn normalize(counts: &[u64]) -> Vec<u32> {
    let total: u64 = counts.iter().sum();
    let mut freq: Vec<u32> = counts
        .iter()
        .map(|&c| {
            if c == 0 {
                0
            } else {
                ((c * u64::from(PROB_TOTAL)) / total).max(1) as u32
            }
        })
        .collect();
    let mut sum: i64 = freq.iter().map(|&f| i64::from(f)).sum();
    while sum != i64::from(PROB_TOTAL) {
        let (i, _) = freq
            .iter()
            .enumerate()
            .max_by_key(|&(i, &f)| (f, std::cmp::Reverse(i)))
            .unwrap();
        if sum > i64::from(PROB_TOTAL) {
            let take = (sum - i64::from(PROB_TOTAL)).min(i64::from(freq[i]) - 1);
            freq[i] -= take as u32;
            sum -= take;
        } else {
            freq[i] += (i64::from(PROB_TOTAL) - sum) as u32;
            sum = i64::from(PROB_TOTAL);
        }
    }
    freq
}

fn encode_rans(residuals: &[[u32; 3]]) -> [Vec<u8>; 3] {
    let mut counts = vec![0u64; CONTEXTS * SYMBOLS];
    let mut items = Vec::with_capacity(3 * residuals.len());
    let mut raw = BitWriter::default();
    let mut previous = [0u32; 3];
    for r in residuals {
        for comp in 0..3 {
            let c = context(comp, r, &previous);
            let (s, bits, n) = symbol(r[comp]);
            counts[c * SYMBOLS + s as usize] += 1;
            items.push((c, s as usize));
            raw.put(bits, n);
        }
        previous = *r;
    }
    let mut tables_out = BitWriter::default();
    let mut tables = Vec::with_capacity(CONTEXTS);
    for c in 0..CONTEXTS {
        let counts = &counts[c * SYMBOLS..(c + 1) * SYMBOLS];
        if counts.iter().all(|&n| n == 0) {
            tables_out.put(0, 1);
            tables.push(None);
            continue;
        }
        tables_out.put(1, 1);
        let freq = normalize(counts);
        for &f in &freq {
            if f == 0 {
                tables_out.put(0, 1);
            } else {
                tables_out.put(1, 1);
                tables_out.put(f - 1, PROB_BITS);
            }
        }
        tables.push(Some(table(freq)));
    }
    let mut x = RANS_LOW;
    let mut stream = Vec::with_capacity(items.len());
    for &(c, s) in items.iter().rev() {
        let t = tables[c].as_ref().unwrap();
        let (f, start) = (t.freq[s], t.cum[s]);
        let limit = ((RANS_LOW >> PROB_BITS) << 8) * f;
        while x >= limit {
            stream.push(x as u8);
            x >>= 8;
        }
        x = ((x / f) << PROB_BITS) + (x % f) + start;
    }
    stream.extend(x.to_le_bytes());
    stream.reverse();
    [tables_out.finish(), stream, raw.finish()]
}

fn zigzag(d: i64) -> u32 {
    let d = d as i32;
    ((d << 1) ^ (d >> 31)) as u32
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend((b.len() as u32).to_le_bytes());
    out.extend(b);
}

/// `part`'s payload. Its triangles must already be in the order the index
/// codec returns them (see `ordered`).
fn encode_part(part: &Part) -> Vec<u8> {
    let topo = topology(&part.triangles, part.coords.len());
    let residuals: Vec<[u32; 3]> = (0..part.coords.len())
        .map(|v| {
            let p = predict(v as u32, &part.triangles, &topo, &part.coords);
            std::array::from_fn(|i| zigzag(i64::from(part.coords[v][i]) - p[i]))
        })
        .collect();
    let index =
        meshopt::encode_index_buffer(part.triangles.as_flattened(), part.coords.len()).unwrap();
    let [tables, stream, raw] = encode_rans(&residuals);
    let mut out = Vec::new();
    match &part.name {
        None => out.push(0),
        Some(n) => {
            out.push(1);
            put_bytes(&mut out, n.as_bytes());
        }
    }
    out.push(part.step as u8);
    out.extend((part.coords.len() as u32).to_le_bytes());
    out.extend((part.triangles.len() as u32).to_le_bytes());
    put_bytes(&mut out, &index);
    put_bytes(&mut out, &tables);
    put_bytes(&mut out, &stream);
    put_bytes(&mut out, &raw);
    out
}

fn chunk(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
    let stored = zstd::bulk::compress(payload, 3).unwrap();
    out.extend(tag);
    out.extend(1u16.to_le_bytes());
    out.extend((payload.len() as u64).to_le_bytes());
    out.extend((stored.len() as u64).to_le_bytes());
    out.extend(crc32fast::hash(&stored).to_le_bytes());
    out.extend(&stored);
}

fn write_file(parts: &[Part]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend(1u16.to_le_bytes());
    for p in parts {
        chunk(&mut out, b"PART", &encode_part(p));
    }
    out
}

/// `coords` and `triangles` renumbered in first use and turned as the index
/// codec gives them back, as a writer stores them.
fn ordered(name: &str, coords: &[[i32; 3]], triangles: &[[u32; 3]]) -> Part {
    let mut renumber = vec![NONE; coords.len()];
    let mut out = Vec::new();
    let tris: Vec<[u32; 3]> = triangles
        .iter()
        .map(|t| {
            t.map(|v| {
                let n = &mut renumber[v as usize];
                if *n == NONE {
                    *n = out.len() as u32;
                    out.push(coords[v as usize]);
                }
                *n
            })
        })
        .collect();
    let encoded = meshopt::encode_index_buffer(tris.as_flattened(), out.len()).unwrap();
    let stored: Vec<u32> = meshopt::decode_index_buffer(&encoded, 3 * tris.len()).unwrap();
    Part {
        name: Some(name.to_owned()),
        step: -7,
        coords: out,
        triangles: stored.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect(),
    }
}

/// A closed box from `lo` to `hi`, on the grid.
fn cube(name: &str, lo: [i32; 3], hi: [i32; 3]) -> Part {
    let c = |i: usize| {
        [
            if i & 1 == 0 { lo[0] } else { hi[0] },
            if i & 2 == 0 { lo[1] } else { hi[1] },
            if i & 4 == 0 { lo[2] } else { hi[2] },
        ]
    };
    let coords: Vec<[i32; 3]> = (0..8).map(c).collect();
    let tris = [
        [0, 2, 1],
        [1, 2, 3],
        [4, 5, 6],
        [5, 7, 6],
        [0, 1, 4],
        [1, 5, 4],
        [2, 6, 3],
        [3, 6, 7],
        [0, 4, 2],
        [2, 4, 6],
        [1, 3, 5],
        [3, 7, 5],
    ];
    ordered(name, &coords, &tris)
}

// ------------------------------------------------------------------ tests

#[test]
fn parts_come_back_as_they_were_written() {
    let parts = vec![
        cube("Base", [0, 0, 0], [1280, 1280, 256]),
        cube("Figure", [-640, 300, 256], [512, 900, 6400]),
    ];
    let read = read_parts(&write_file(&parts)).unwrap();
    assert_eq!(read, parts);
    // Step -7: 1280 grid units are 10 mm.
    let mm = read[0].positions();
    assert!(mm.iter().any(|p| *p == [10.0, 10.0, 2.0]));
}

#[test]
fn every_part_is_a_named_model_of_the_scene() {
    let parts = vec![
        cube("Base", [0, 0, 0], [1280, 1280, 256]),
        cube("Figure", [0, 0, 300], [512, 512, 900]),
    ];
    let loaded =
        load_mesh_from_reader(MeshFileType::Crumb, &mut Cursor::new(write_file(&parts))).unwrap();
    let graph = &loaded.graph;
    let NodeKind::Group { children } = &graph.node(graph.roots()[0]).unwrap().kind else {
        panic!("the root is a group");
    };
    let names: Vec<String> = children
        .iter()
        .filter_map(|&id| match &graph.node(id)?.kind {
            NodeKind::Leaf(LeafPayload::Mesh(mesh)) => mesh.meta().as_ref()?.name.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["Base", "Figure"]);
}

#[test]
fn chunks_other_than_parts_are_skipped() {
    let mut bytes = write_file(&[cube("Base", [0, 0, 0], [128, 128, 128])]);
    chunk(&mut bytes, b"SUPP", b"{\"supports\": []}");
    assert_eq!(read_parts(&bytes).unwrap().len(), 1);
}

#[test]
fn broken_files_are_refused() {
    let good = write_file(&[cube("Base", [0, 0, 0], [128, 128, 128])]);
    let refused = |bytes: &[u8]| read_parts(bytes).is_err();
    // Not a crumb.
    assert!(refused(b"solid cube\nendsolid\n"));
    // Another container version.
    let mut other = good.clone();
    other[8] = 2;
    assert!(refused(&other));
    // A byte of the data changed: the CRC tells.
    let mut flipped = good.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 0x40;
    assert!(refused(&flipped));
    // Cut short.
    assert!(refused(&good[..good.len() - 5]));
    // A declared length that is not the data's, either way.
    for lie in [1u64, 1 << 40] {
        let mut lied = good.clone();
        lied[16..24].copy_from_slice(&lie.to_le_bytes());
        assert!(refused(&lied));
    }
}

#[test]
fn a_step_out_of_range_is_refused() {
    let mut part = cube("Base", [0, 0, 0], [128, 128, 128]);
    part.step = 1;
    assert!(read_parts(&write_file(&[part])).is_err());
}

/// The format's samples, from `CRUMB_SAMPLES` (a folder with `Boar4.crumb`
/// and `Dragonborn Great Weapon Fighter2.crumb`), against the counts and
/// sums its `EXPECTED.txt` gives.
#[test]
#[ignore = "needs the format's samples in CRUMB_SAMPLES"]
fn the_format_samples_read_as_expected() {
    let dir = std::path::PathBuf::from(std::env::var("CRUMB_SAMPLES").unwrap());
    let expected = [
        (
            "Dragonborn Great Weapon Fighter2",
            237_298,
            473_164,
            [1_868_781_030i64, 991_585_183, 451_665_626],
            168_177_230_062u64,
        ),
        (
            "Boar4",
            584_389,
            1_184_818,
            [-5_496_795, -8_329_379, 1_644_291_272],
            1_048_357_912_354,
        ),
        (
            "Dragonborn Warlock Male presupported",
            180_142,
            359_304,
            [1_401_737_700, 752_395_487, 298_934_636],
            97_003_294_336,
        ),
    ];
    for (name, vertices, triangles, sums, indices) in expected {
        let bytes = std::fs::read(dir.join(format!("{name}.crumb"))).unwrap();
        let parts = read_parts(&bytes).unwrap();
        assert_eq!(parts.len(), 1);
        let p = &parts[0];
        assert_eq!(p.name.as_deref(), Some(name));
        assert_eq!(p.step, -7);
        assert_eq!(p.coords.len(), vertices);
        assert_eq!(p.triangles.len(), triangles);
        let got: [i64; 3] = std::array::from_fn(|k| p.coords.iter().map(|c| i64::from(c[k])).sum());
        assert_eq!(got, sums);
        let index_sum: u64 = p.triangles.iter().flatten().map(|&i| u64::from(i)).sum();
        assert_eq!(index_sum, indices);
    }
}
