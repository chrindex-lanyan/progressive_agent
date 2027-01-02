//! A single disposable, append-only file view. The OS removes the file at
//! last close, including on process exit. Nothing here is a recovery source.
use memmap2::{MmapOptions, MmapRaw};
use std::{
    fs::File,
    io::{self, Write},
};

pub(super) struct MappedFile {
    view: MmapRaw,
    file: File,
    used: usize,
}

impl MappedFile {
    pub(super) fn new(capacity: u64) -> io::Result<Self> {
        // Linux can terminate the process with SIGXFSZ before set_len
        // returns an error, even for a sparse file with no allocated pages.
        #[cfg(target_os = "linux")]
        let capacity = {
            use nix::sys::resource::{Resource, getrlimit};
            capacity.min(getrlimit(Resource::RLIMIT_FSIZE)?.0)
        };
        let file = tempfile::tempfile()?;
        #[cfg(windows)]
        make_sparse(&file)?;
        file.set_len(capacity)?;
        let view = MmapOptions::new()
            .no_probe_handle()
            .map_raw_read_only(&file)?;
        Ok(Self {
            view,
            file,
            used: 0,
        })
    }

    /// A failed append ends admission. Previously published bytes stay valid.
    pub(super) fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > self.view.len() - self.used {
            return Err(io::ErrorKind::StorageFull.into());
        }
        // Ordinary I/O surfaces allocation failures on a sparse file as errors.
        self.file.write_all(bytes)?;
        self.used += bytes.len();
        // Windows does not guarantee a mapped view is coherent with WriteFile.
        // Check only this new range once, before publishing its position.
        #[cfg(windows)]
        if !self.bytes().ends_with(bytes) {
            self.used -= bytes.len();
            return Err(io::Error::other("mapped cache write not visible"));
        }
        Ok(())
    }

    pub(super) fn bytes(&self) -> &[u8] {
        // SAFETY: The private tempfile is sized before mapping and never
        // truncated. Only append writes, under &mut self, beyond this prefix.
        // The view outlives this borrow and used never exceeds its length.
        unsafe { std::slice::from_raw_parts(self.view.as_ptr(), self.used) }
    }
}

#[cfg(windows)]
fn make_sparse(file: &File) -> io::Result<()> {
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Storage::FileSystem::FILE_ATTRIBUTE_COMPRESSED,
        System::{
            IO::DeviceIoControl,
            Ioctl::{FSCTL_SET_COMPRESSION, FSCTL_SET_SPARSE},
        },
    };

    let control = |code, input, len| {
        let mut returned = 0;
        // SAFETY: Synchronous private handle, live input (or null for no
        // input), valid byte count output, and no output buffer required.
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                code,
                input,
                len,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    // A temp directory can pass NTFS compression down to a new file.
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_COMPRESSED != 0 {
        let none = 0u16;
        control(
            FSCTL_SET_COMPRESSION,
            (&raw const none).cast(),
            size_of::<u16>() as u32,
        )?;
    }
    control(FSCTL_SET_SPARSE, null(), 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_prefix_survives_cross_page_appends_and_capacity_exhaustion() {
        let mut cache = MappedFile::new(65_541).unwrap();
        assert!(cache.bytes().is_empty());
        let first = vec![0x31; 65_535];
        cache.append(&first).unwrap();
        assert_eq!(cache.bytes(), first);
        cache.append(b"second").unwrap();
        let expected = [first.as_slice(), b"second"].concat();
        assert_eq!(cache.bytes(), expected);
        assert_eq!(
            cache.append(b"x").unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
        assert_eq!(cache.bytes(), expected);
    }
}
