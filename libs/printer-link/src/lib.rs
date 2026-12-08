/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! Sends a printer file to a resin printer on the local network, and starts
//! the print. One protocol so far: SDCP v3, the one ELEGOO's network printers
//! speak ([`sdcp`], written from its published specification); and shows a
//! printer's camera ([`camera`]). Everything here blocks: callers run it on a
//! worker.

pub mod camera;
pub mod http;
pub mod sdcp;

#[cfg(test)]
mod tests_camera;
#[cfg(test)]
mod tests_sdcp;
