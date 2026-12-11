/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! A ZIP written front to back, as the Anycubic machines take them: each
//! entry deflated, its sizes in a data descriptor after it (flag 8), and the
//! central directory at the end.
//!
//! Entries are compressed before they are handed in, so a caller can deflate
//! many of them at once on its own threads and only the writing stays in
//! order.

use std::io::{self, Write};

use flate2::Compression;
use flate2::write::DeflateEncoder;

const LOCAL_HEADER: u32 = 0x0403_4b50;
const DATA_DESCRIPTOR: u32 = 0x0807_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const END_OF_CENTRAL: u32 = 0x0605_4b50;

/// Version 2.0: deflate and data descriptors.
const VERSION: u16 = 20;
/// Sizes and CRC follow the data.
const FLAG_DATA_DESCRIPTOR: u16 = 8;
const METHOD_DEFLATE: u16 = 8;
/// 1980-01-01 00:00, the date a stream without a clock writes.
const DOS_DATE: u16 = 0x21;
/// A plain file readable by everyone (`-rw-r--r--`).
const UNIX_FILE: u32 = 0o100_644 << 16;

/// One entry ready to write: its deflated bytes, CRC and full length.
pub(crate) struct Deflated {
    bytes: Vec<u8>,
    crc: u32,
    size: u64,
}

impl Deflated {
    /// Deflates `data` at the level every entry of these files uses.
    pub(crate) fn of(data: &[u8]) -> io::Result<Self> {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data)?;
        Ok(Self {
            bytes: encoder.finish()?,
            crc: crc32fast::hash(data),
            size: data.len() as u64,
        })
    }
}

struct Written {
    name: Vec<u8>,
    crc: u32,
    compressed: u32,
    size: u32,
    offset: u32,
}

/// Writes entries one after another into `out`.
pub(crate) struct StreamZip<W: Write> {
    out: W,
    at: u64,
    written: Vec<Written>,
}

fn too_large() -> io::Error {
    io::Error::other("the printer file passes 4 GiB, which this ZIP cannot hold")
}

fn small(value: u64) -> io::Result<u32> {
    u32::try_from(value).map_err(|_| too_large())
}

impl<W: Write> StreamZip<W> {
    pub(crate) fn new(out: W) -> Self {
        Self {
            out,
            at: 0,
            written: Vec::new(),
        }
    }

    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.at += bytes.len() as u64;
        Ok(())
    }

    /// Deflates `data` here and writes it as `name`.
    pub(crate) fn add(&mut self, name: &str, data: &[u8]) -> io::Result<()> {
        let deflated = Deflated::of(data)?;
        self.add_deflated(name, &deflated)
    }

    /// Writes an entry deflated beforehand.
    pub(crate) fn add_deflated(&mut self, name: &str, entry: &Deflated) -> io::Result<()> {
        let offset = small(self.at)?;
        let name_bytes = name.as_bytes();
        let name_length = u16::try_from(name_bytes.len()).map_err(|_| too_large())?;
        let compressed = small(entry.bytes.len() as u64)?;
        let size = small(entry.size)?;

        let mut header = Vec::with_capacity(30 + name_bytes.len());
        header.extend_from_slice(&LOCAL_HEADER.to_le_bytes());
        header.extend_from_slice(&VERSION.to_le_bytes());
        header.extend_from_slice(&FLAG_DATA_DESCRIPTOR.to_le_bytes());
        header.extend_from_slice(&METHOD_DEFLATE.to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes());
        header.extend_from_slice(&DOS_DATE.to_le_bytes());
        // CRC and sizes come in the data descriptor.
        header.extend_from_slice(&[0; 12]);
        header.extend_from_slice(&name_length.to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes());
        header.extend_from_slice(name_bytes);
        self.put(&header)?;
        self.put(&entry.bytes)?;

        let mut descriptor = Vec::with_capacity(16);
        descriptor.extend_from_slice(&DATA_DESCRIPTOR.to_le_bytes());
        descriptor.extend_from_slice(&entry.crc.to_le_bytes());
        descriptor.extend_from_slice(&compressed.to_le_bytes());
        descriptor.extend_from_slice(&size.to_le_bytes());
        self.put(&descriptor)?;

        self.written.push(Written {
            name: name_bytes.to_vec(),
            crc: entry.crc,
            compressed,
            size,
            offset,
        });
        Ok(())
    }

    /// Writes the central directory and hands the sink back.
    pub(crate) fn finish(mut self) -> io::Result<W> {
        let start = small(self.at)?;
        let count = u16::try_from(self.written.len()).map_err(|_| too_large())?;
        let mut directory = Vec::new();
        for entry in &self.written {
            directory.extend_from_slice(&CENTRAL_HEADER.to_le_bytes());
            directory.extend_from_slice(&VERSION.to_le_bytes());
            directory.extend_from_slice(&VERSION.to_le_bytes());
            directory.extend_from_slice(&FLAG_DATA_DESCRIPTOR.to_le_bytes());
            directory.extend_from_slice(&METHOD_DEFLATE.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&DOS_DATE.to_le_bytes());
            directory.extend_from_slice(&entry.crc.to_le_bytes());
            directory.extend_from_slice(&entry.compressed.to_le_bytes());
            directory.extend_from_slice(&entry.size.to_le_bytes());
            directory.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            // Extra, comment, disk, internal attributes.
            directory.extend_from_slice(&[0; 8]);
            directory.extend_from_slice(&UNIX_FILE.to_le_bytes());
            directory.extend_from_slice(&entry.offset.to_le_bytes());
            directory.extend_from_slice(&entry.name);
        }
        let size = small(directory.len() as u64)?;
        self.put(&directory)?;

        let mut end = Vec::with_capacity(22);
        end.extend_from_slice(&END_OF_CENTRAL.to_le_bytes());
        end.extend_from_slice(&[0; 4]);
        end.extend_from_slice(&count.to_le_bytes());
        end.extend_from_slice(&count.to_le_bytes());
        end.extend_from_slice(&size.to_le_bytes());
        end.extend_from_slice(&start.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        self.put(&end)?;
        self.out.flush()?;
        Ok(self.out)
    }
}
