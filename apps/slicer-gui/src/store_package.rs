/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Whether Breadslicer runs from its Microsoft Store package (#923). The
//! Store package carries the same program as the installer; run from the
//! package, Breadslicer leaves its updates to the Store and its links to the
//! package's manifest.

use std::sync::OnceLock;

/// Where the Store sends its updates.
pub(crate) const STORE_UPDATES: &str = "ms-windows-store://downloadsandupdates";

/// Whether this process runs from an installed package, asked once.
pub(crate) fn from_store() -> bool {
    static PACKAGED: OnceLock<bool> = OnceLock::new();
    *PACKAGED.get_or_init(packaged)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn packaged() -> bool {
    use windows_sys::Win32::Foundation::APPMODEL_ERROR_NO_PACKAGE;
    use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
    let mut length = 0u32;
    // With no room for the name, a packaged process answers that the
    // buffer is too small; any other one, that it has no package.
    // SAFETY: a zero length and a null buffer only ask for the length.
    let answer = unsafe { GetCurrentPackageFullName(&mut length, std::ptr::null_mut()) };
    answer != APPMODEL_ERROR_NO_PACKAGE
}

#[cfg(not(windows))]
fn packaged() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_run_by_cargo_is_not_from_the_store() {
        assert!(!from_store());
    }
}
