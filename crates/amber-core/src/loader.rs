//! arm64 Linux `Image` loader. Parses the 64-byte header (booting.rst) to find
//! where the kernel wants to live, then copies it into guest RAM. No bzImage,
//! no PVH: arm64 has exactly one boot protocol and this is it.

use crate::memory::GuestMemory;
use crate::{layout, Error, Result};
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// "ARM\x64" little-endian, at byte offset 0x38 of the Image header.
const ARM64_MAGIC: u32 = 0x644d_5241;

pub struct LoadedKernel {
    /// Guest-physical entry point: where the vcpu PC must be set.
    pub entry: u64,
}

/// Read an arm64 `Image` file into guest memory and return its entry point.
///
/// Modern kernels set `text_offset` to 0 and require the loader to place the
/// image at a 2 MiB-aligned base. We place it at `RAM_BASE + KERNEL_OFFSET`,
/// which is 2 MiB-aligned, and honor a nonzero `text_offset` if an older kernel
/// sets one.
///
/// It goes through a small buffer: macOS keeps charging the process for a large one
/// after it is freed, for as long as the VM runs.
pub fn load_kernel(mem: &GuestMemory, image: &Path) -> Result<LoadedKernel> {
    let unreadable = |e| Error::Loader(format!("cannot read kernel {}: {e}", image.display()));
    let mut file = File::open(image).map_err(unreadable)?;
    let mut header = [0u8; 64];
    file.read_exact(&mut header).map_err(unreadable)?;
    let magic = u32::from_le_bytes(header[0x38..0x3c].try_into().unwrap());
    if magic != ARM64_MAGIC {
        return Err(Error::Loader(format!("bad arm64 magic {magic:#x}")));
    }
    let text_offset = u64::from_le_bytes(header[0x08..0x10].try_into().unwrap());

    let load_off = if text_offset == 0 {
        layout::KERNEL_OFFSET
    } else {
        text_offset
    };
    let entry = mem.base() + load_off;
    mem.write(entry, &header)?;
    let mut at = entry + header.len() as u64;
    let mut chunk = [0u8; 64 << 10];
    loop {
        match file.read(&mut chunk).map_err(unreadable)? {
            0 => return Ok(LoadedKernel { entry }),
            n => {
                mem.write(at, &chunk[..n])?;
                at += n as u64;
            }
        }
    }
}

/// Place an optional initramfs high in RAM and return (start, end) guest-physical
/// addresses for the DTB to advertise via /chosen. Returns None if there is none.
pub fn load_initramfs(mem: &GuestMemory, initrd: Option<&[u8]>) -> Result<Option<(u64, u64)>> {
    let Some(data) = initrd else { return Ok(None) };
    // Put it in the top quarter of RAM, page aligned, clear of the kernel.
    let start = mem.base() + (mem.len() as u64 / 4) * 3;
    let start = (start + 0xfff) & !0xfff;
    mem.write(start, data)?;
    Ok(Some((start, start + data.len() as u64)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(name: &str, image: &[u8], ram: usize) -> (Result<LoadedKernel>, GuestMemory) {
        let path = std::env::temp_dir().join(format!("amber-kernel-{}-{name}", std::process::id()));
        std::fs::write(&path, image).unwrap();
        let mem = GuestMemory::new(layout::RAM_BASE, ram).unwrap();
        let loaded = load_kernel(&mem, &path);
        std::fs::remove_file(&path).unwrap();
        (loaded, mem)
    }

    fn image(len: usize, text_offset: u64) -> Vec<u8> {
        let mut image: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        image[0x08..0x10].copy_from_slice(&text_offset.to_le_bytes());
        image[0x38..0x3c].copy_from_slice(&ARM64_MAGIC.to_le_bytes());
        image
    }

    #[test]
    fn the_whole_kernel_lands_at_its_entry_point() {
        for (text_offset, at) in [(0, layout::KERNEL_OFFSET), (0x8_0000, 0x8_0000)] {
            let image = image(300_001, text_offset);
            let (loaded, mem) = load("whole", &image, 8 << 20);
            let entry = loaded.unwrap().entry;
            assert_eq!(entry, layout::RAM_BASE + at);
            let mut placed = vec![0; image.len()];
            assert!(mem.ram().read(entry, &mut placed));
            assert!(placed == image);
        }
    }

    #[test]
    fn a_kernel_that_cannot_boot_is_refused() {
        let good = image(300_001, 0);
        assert!(load("short", &good[..63], 8 << 20).0.is_err());
        assert!(load("magic", &[0; 4096], 8 << 20).0.is_err());
        assert!(load("ram", &good, layout::KERNEL_OFFSET as usize + 200_000).0.is_err());
        let mem = GuestMemory::new(layout::RAM_BASE, 8 << 20).unwrap();
        assert!(load_kernel(&mem, Path::new("/nonexistent")).is_err());
    }
}
