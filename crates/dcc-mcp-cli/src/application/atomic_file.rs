//! Shared atomic file replacement for state written by the CLI.

use std::io;
use std::path::Path;

use tempfile::NamedTempFile;

/// Atomically replace `destination` with an already synced temporary file.
///
/// Windows requires `MoveFileExW` with replace/write-through flags when the
/// destination already exists. Keeping that path here ensures lifecycle
/// records and install receipts use the same replacement semantics.
pub(crate) fn replace(temporary: NamedTempFile, destination: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        temporary
            .persist(destination)
            .map(|_| ())
            .map_err(|error| error.error)
    }

    #[cfg(windows)]
    {
        let temporary = temporary.into_temp_path();
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_TEMPORARY, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, SetFileAttributesW,
        };
        let from = temporary
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let attributes = unsafe { GetFileAttributesW(from.as_ptr()) };
        if attributes != INVALID_FILE_ATTRIBUTES
            && attributes & FILE_ATTRIBUTE_TEMPORARY != 0
            && unsafe { SetFileAttributesW(from.as_ptr(), attributes & !FILE_ATTRIBUTE_TEMPORARY) }
                == 0
        {
            return Err(io::Error::last_os_error());
        }
        let to = destination
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let ok = unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
