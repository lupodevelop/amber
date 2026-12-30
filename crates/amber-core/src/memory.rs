//! Guest RAM: one anonymous mmap region the backend maps into guest-physical
//! space at `RAM_BASE`. The host pointer is how we write the kernel, the DTB,
//! and (later) restore a snapshot. The backend reads `host_ptr`/`len` to hand
//! the region to hv_vm_map or KVM_SET_USER_MEMORY_REGION.

use crate::{Error, Result};
use std::ptr::NonNull;
use std::sync::OnceLock;

/// Empties the whole host pages at `(host, guest-physical address, length)`.
pub type EmptyPages = fn(*mut u8, u64, usize) -> std::io::Result<()>;

pub struct GuestMemory {
    host: NonNull<u8>,
    len: usize,
    base: u64,
    empty_pages: OnceLock<EmptyPages>,
}

// The region is owned exclusively by the Vm; sharing across threads is mediated
// above this type. Marking Send lets the Vm move to a vcpu thread.
unsafe impl Send for GuestMemory {}

impl GuestMemory {
    /// Allocate `len` bytes of guest RAM mapped at guest-physical `base`.
    pub fn new(base: u64, len: usize) -> Result<Self> {
        // MAP_ANON | MAP_PRIVATE, readable and writable. The guest's executable
        // mapping is granted separately by the backend's memory flags.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::Mmap(std::io::Error::last_os_error()));
        }
        Ok(Self {
            host: NonNull::new(ptr as *mut u8)
                .ok_or_else(|| Error::Mmap(std::io::Error::other("mmap returned null")))?,
            len,
            base,
            empty_pages: OnceLock::new(),
        })
    }

    /// Map a snapshot's `mem.bin` as guest RAM **copy-on-write**: reads come from
    /// the file's page cache (shared across every fork of the same template),
    /// writes fault a private anonymous copy. This is what makes a fork cheap — no
    /// up-front copy of the whole image, and forks share all the pages they never
    /// touch. `len` is the guest RAM size (the file is exactly that big).
    pub fn from_snapshot_cow(base: u64, path: &std::path::Path) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open(path).map_err(Error::Mmap)?;
        let len = file.metadata().map_err(Error::Mmap)?.len() as usize;
        // MAP_PRIVATE on a file fd is copy-on-write; the mapping survives closing
        // the fd (the kernel keeps the reference), so `file` may drop right after.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::Mmap(std::io::Error::last_os_error()));
        }
        Ok(Self {
            host: NonNull::new(ptr as *mut u8)
                .ok_or_else(|| Error::Mmap(std::io::Error::other("mmap returned null")))?,
            len,
            base,
            empty_pages: OnceLock::new(),
        })
    }

    pub fn base(&self) -> u64 {
        self.base
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn host_ptr(&self) -> *mut u8 {
        self.host.as_ptr()
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copy `bytes` into the guest at guest-physical `gpa`. Used to place the
    /// kernel image and the DTB before boot.
    pub fn write(&self, gpa: u64, bytes: &[u8]) -> Result<()> {
        if !self.ram().write(gpa, bytes) {
            return Err(Error::Loader(format!("write {:#x}+{} out of range", gpa, bytes.len())));
        }
        Ok(())
    }

    /// A cheap copyable view of guest RAM for device emulation. Devices read
    /// descriptor rings and data buffers through it. Single-threaded use only
    /// (the vcpu thread), and it must not outlive the `GuestMemory` it views.
    pub fn ram(&self) -> GuestRam {
        GuestRam {
            host: self.host.as_ptr(),
            base: self.base,
            len: self.len,
            empty_pages: self.empty_pages.get().copied().unwrap_or(|p, _, len| empty_pages(p, len)),
        }
    }

    /// For a backend whose guest does not follow changes to the host's mapping: how
    /// to empty pages for both. Set it before the devices get their view.
    pub fn on_empty_pages(&self, f: EmptyPages) {
        let _ = self.empty_pages.set(f);
    }
}

/// Drop the contents of whole host pages and give their memory back. On macOS advice
/// is not enough: it does nothing to a snapshot's copy-on-write pages, and other pages
/// are not counted again when they are reused. So they are replaced by new ones.
pub fn empty_pages(host: *mut u8, len: usize) -> std::io::Result<()> {
    let p = host.cast();
    let ok = unsafe {
        if cfg!(target_os = "macos") {
            let (rw, new) = (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_FIXED | libc::MAP_ANON | libc::MAP_PRIVATE);
            libc::mmap(p, len, rw, new, -1, 0) != libc::MAP_FAILED
        } else {
            libc::madvise(p, len, libc::MADV_DONTNEED) == 0
        }
    };
    if ok { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// A raw, copyable window into guest RAM. Holds no lifetime, so the caller is
/// responsible for keeping the owning `GuestMemory` alive (it does: the devices
/// holding views live inside the run scope, which the `GuestMemory` outlives).
/// Out-of-range accesses are rejected.
#[derive(Clone, Copy)]
pub struct GuestRam {
    host: *mut u8,
    base: u64,
    len: usize,
    empty_pages: EmptyPages,
}

// Devices hold a GuestRam and now live behind a Mutex shared with secondary
// vcpu threads. The pointed-to region outlives them (see above), and guest RAM
// is inherently concurrently mutated by the guest's own CPUs anyway; every host
// access is bounds-checked.
unsafe impl Send for GuestRam {}

impl GuestRam {
    /// A view of `backing` at any guest address, for proofs in other modules.
    #[cfg(kani)]
    pub(crate) fn any_over(backing: &mut [u8]) -> Self {
        GuestRam { host: backing.as_mut_ptr(), base: kani::any(), len: backing.len(), empty_pages: |_, _, _| Ok(()) }
    }

    fn offset(&self, gpa: u64, n: usize) -> Option<usize> {
        let off = gpa.checked_sub(self.base)? as usize;
        (off.checked_add(n)? <= self.len).then_some(off)
    }

    /// Whether `[gpa, gpa+n)` lies within guest RAM — device code uses it to reject
    /// a hostile descriptor before trusting its length.
    pub fn in_range(&self, gpa: u64, n: usize) -> bool {
        self.offset(gpa, n).is_some()
    }

    /// Give the host pages that lie entirely in `[start, end)` back to the host. The
    /// guest reads zeros there until it writes again.
    pub fn discard(&self, start: u64, end: u64) {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let Some((start, end)) = whole_pages(start, end, page) else { return };
        let len = (end - start) as usize;
        let Some(host) = self.host_ptr_at(start, len) else { return };
        // Halfway through, host and guest could see different memory: stop the VM.
        (self.empty_pages)(host, start, len).expect("give guest memory back");
    }

    /// Host pointer for a guest-physical range, if it lies within RAM.
    fn host_ptr_at(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let off = self.offset(gpa, len)?;
        Some(unsafe { self.host.add(off) })
    }

    pub fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        match self.offset(gpa, buf.len()) {
            Some(off) => unsafe {
                std::ptr::copy_nonoverlapping(self.host.add(off), buf.as_mut_ptr(), buf.len());
                true
            },
            None => false,
        }
    }

    pub fn write(&self, gpa: u64, buf: &[u8]) -> bool {
        match self.offset(gpa, buf.len()) {
            Some(off) => unsafe {
                std::ptr::copy_nonoverlapping(buf.as_ptr(), self.host.add(off), buf.len());
                true
            },
            None => false,
        }
    }

    pub fn read_u16(&self, gpa: u64) -> u16 {
        let mut b = [0u8; 2];
        self.read(gpa, &mut b);
        u16::from_le_bytes(b)
    }

    pub fn read_u32(&self, gpa: u64) -> u32 {
        let mut b = [0u8; 4];
        self.read(gpa, &mut b);
        u32::from_le_bytes(b)
    }

    pub fn read_u64(&self, gpa: u64) -> u64 {
        let mut b = [0u8; 8];
        self.read(gpa, &mut b);
        u64::from_le_bytes(b)
    }

    pub fn write_u16(&self, gpa: u64, v: u16) {
        self.write(gpa, &v.to_le_bytes());
    }

    pub fn write_u32(&self, gpa: u64, v: u32) {
        self.write(gpa, &v.to_le_bytes());
    }
}

/// The part of `[start, end)` made of whole pages. A host page can be larger than a
/// guest one, and the rest of a partly covered page is still in use by the guest.
fn whole_pages(start: u64, end: u64, page: u64) -> Option<(u64, u64)> {
    let start = start.checked_next_multiple_of(page)?;
    let end = end - end % page;
    (start < end).then_some((start, end))
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.host.as_ptr() as *mut libc::c_void, self.len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x4000_0000;

    fn mem(len: usize) -> GuestMemory {
        GuestMemory::new(BASE, len).unwrap()
    }

    #[test]
    fn write_then_read_roundtrips() {
        let m = mem(0x1000);
        let r = m.ram();
        assert!(r.write(BASE + 8, &[1, 2, 3, 4]));
        let mut b = [0u8; 4];
        assert!(r.read(BASE + 8, &mut b));
        assert_eq!(b, [1, 2, 3, 4]);
    }

    #[test]
    fn typed_accessors_are_little_endian() {
        let m = mem(0x1000);
        let r = m.ram();
        r.write_u32(BASE + 16, 0x0403_0201);
        assert_eq!(r.read_u32(BASE + 16), 0x0403_0201);
        let mut b = [0u8; 4];
        r.read(BASE + 16, &mut b);
        assert_eq!(b, [1, 2, 3, 4]);
        r.write_u16(BASE + 32, 0xbeef);
        assert_eq!(r.read_u16(BASE + 32), 0xbeef);
    }

    #[test]
    fn reads_below_base_are_rejected() {
        let m = mem(0x1000);
        let r = m.ram();
        let mut b = [9u8; 4];
        assert!(!r.read(BASE - 1, &mut b));
        // A rejected typed read returns zero, never reads host memory.
        assert_eq!(r.read_u32(0), 0);
        assert_eq!(r.read_u64(BASE - 8), 0);
    }

    #[test]
    fn accesses_past_the_end_are_rejected() {
        let m = mem(0x1000);
        let r = m.ram();
        let mut b = [0u8; 16];
        // Starts in range but runs off the end.
        assert!(!r.read(BASE + 0x1000 - 8, &mut b));
        assert!(!r.write(BASE + 0x1000 - 8, &b));
        // Exactly the last byte is fine.
        assert!(r.write(BASE + 0x1000 - 1, &[7]));
        assert!(r.in_range(BASE + 0x1000 - 1, 1));
        assert!(!r.in_range(BASE + 0x1000 - 1, 2));
        assert!(!r.in_range(BASE + 0x1000, 1));
    }

    #[test]
    fn address_arithmetic_does_not_overflow() {
        let m = mem(0x1000);
        let r = m.ram();
        // gpa + len would overflow u64; must be rejected, not panic.
        assert!(!r.in_range(u64::MAX, 16));
        assert!(!r.read(u64::MAX - 2, &mut [0u8; 8]));
        assert_eq!(r.read_u64(u64::MAX), 0);
    }

    #[test]
    fn only_host_pages_given_up_entirely_are_discarded() {
        const HOST: u64 = 16384;
        assert_eq!(whole_pages(HOST, HOST + 4096, HOST), None);
        assert_eq!(whole_pages(4096, HOST, HOST), None);
        assert_eq!(whole_pages(4096, 3 * HOST + 4096, HOST), Some((HOST, 3 * HOST)));
        assert_eq!(whole_pages(HOST, 2 * HOST, HOST), Some((HOST, 2 * HOST)));
        assert_eq!(whole_pages(u64::MAX - 1, u64::MAX, HOST), None);
    }

    #[test]
    fn host_ptr_at_only_inside_range() {
        let m = mem(0x1000);
        let r = m.ram();
        assert!(r.host_ptr_at(BASE, 0x1000).is_some());
        assert!(r.host_ptr_at(BASE, 0x1001).is_none());
        assert!(r.host_ptr_at(BASE - 1, 1).is_none());
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Whatever range the guest gives up, only pages inside it are discarded.
    #[kani::proof]
    fn a_discarded_page_was_given_up_entirely() {
        let (start, end): (u64, u64) = (kani::any(), kani::any());
        let page = if kani::any() { 4096 } else { 16384 };
        if let Some((s, e)) = whole_pages(start, end, page) {
            assert!(start <= s && s < e && e <= end);
            assert!(s % page == 0 && e % page == 0);
        }
    }

    /// For every base, length and guest address, a range is accepted exactly when
    /// it lies inside RAM. The expected answer is computed in u128, where the sums
    /// cannot overflow.
    #[kani::proof]
    fn offset_accepts_exactly_the_ranges_inside_ram() {
        let ram = GuestRam { host: NonNull::dangling().as_ptr(), base: kani::any(), len: kani::any(), empty_pages: |_, _, _| Ok(()) };
        let (gpa, n): (u64, usize) = (kani::any(), kani::any());

        let (start, base) = (gpa as u128, ram.base as u128);
        let inside = start >= base && start - base + n as u128 <= ram.len as u128;

        let off = ram.offset(gpa, n);
        assert_eq!(off.is_some(), inside);
        if let Some(off) = off {
            assert_eq!(off as u128, start - base);
        }
    }

    /// Any guest address and any length up to the buffer: Kani checks that the
    /// copies never leave the backing array. RAM and buffer sizes are bounded.
    #[kani::proof]
    fn reads_and_writes_stay_inside_ram() {
        let mut backing = [0u8; 32];
        let ram = GuestRam::any_over(&mut backing);
        let gpa: u64 = kani::any();
        let mut buf: [u8; 8] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= buf.len());

        assert_eq!(ram.write(gpa, &buf[..n]), ram.in_range(gpa, n));
        assert_eq!(ram.read(gpa, &mut buf[..n]), ram.in_range(gpa, n));
    }
}
