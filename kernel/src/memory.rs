use x86_64::{
    structures::paging::{FrameAllocator, FrameDeallocator, PhysFrame, Size4KiB, RecursivePageTable},
    PhysAddr,
};
use spin::Mutex;
use lazy_static::lazy_static;

lazy_static! {
    pub static ref GLOBAL_MAPPER: Mutex<Option<RecursivePageTable<'static>>> = Mutex::new(None);
    pub static ref GLOBAL_FRAME_ALLOCATOR: Mutex<Option<BitmapFrameAllocator>> = Mutex::new(None);
}

/// Physical address of the boot PML4 built by stage2 (kernel-only address space).
pub const KERNEL_PML4: u64 = 0x70000;

/// stage2 identity maps the first 1GB with 2MB pages, so every physical address
/// below this limit is also a valid kernel virtual address. The frame allocator
/// only hands out frames below it, which lets the kernel read and write any frame
/// (page tables, user pages) directly.
pub const PHYS_LIMIT: u64 = 1 << 30;

const MAX_FRAMES: usize = (PHYS_LIMIT / 4096) as usize;

/// One bit per 4KiB frame below PHYS_LIMIT; 1 = used/reserved. Lives in .bss.
static mut FRAME_BITMAP: [u64; MAX_FRAMES / 64] = [0; MAX_FRAMES / 64];

/// Number of user mappings of each frame (copy-on-write sharing after fork).
/// Only user pages are counted; page tables and kernel frames stay at 0.
static mut FRAME_REFS: [u16; MAX_FRAMES] = [0; MAX_FRAMES];

unsafe extern "C" {
    static _kernel_end: u8;
}

/// A single entry in the system memory map (E820 format).
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct MemoryMapEntry {
    pub base_addr: u64,
    pub len: u64,
    pub entry_type: u32,
    pub acpi_extended: u32,
}

/// A bitmap allocator over the usable E820 frames that supports freeing.
pub struct BitmapFrameAllocator {
    bitmap: &'static mut [u64; MAX_FRAMES / 64],
    total: usize,
    free: usize,
    next: usize, // word index to resume searching from
}

impl BitmapFrameAllocator {
    /// Build the allocator from the bootloader's memory map.
    ///
    /// Everything below the end of the kernel image (and at least the first 2MB:
    /// BIOS data, AP trampoline, boot page tables and stack) stays reserved.
    ///
    /// # Safety
    /// The caller must guarantee that the memory map is valid and accurate, and
    /// call this only once.
    pub unsafe fn init(memory_map: &'static [MemoryMapEntry]) -> Self {
        let bitmap = unsafe { &mut *core::ptr::addr_of_mut!(FRAME_BITMAP) };
        bitmap.fill(u64::MAX);

        let kernel_end = unsafe { core::ptr::addr_of!(_kernel_end) as u64 };
        let reserved_end = core::cmp::max(0x200000, (kernel_end + 0xFFF) & !0xFFF);

        let mut allocator = BitmapFrameAllocator { bitmap, total: 0, free: 0, next: 0 };
        for entry in memory_map.iter().filter(|e| e.entry_type == 1) {
            let start = core::cmp::max((entry.base_addr + 0xFFF) & !0xFFF, reserved_end);
            let end = core::cmp::min((entry.base_addr + entry.len) & !0xFFF, PHYS_LIMIT);
            let mut addr = start;
            while addr < end {
                let idx = (addr / 4096) as usize;
                allocator.bitmap[idx / 64] &= !(1u64 << (idx % 64));
                allocator.total += 1;
                allocator.free += 1;
                addr += 4096;
            }
        }
        crate::serial_println!(
            "MEMORY: Frame allocator: {} usable frames ({} MiB), kernel ends at {:#x}",
            allocator.total, allocator.total / 256, kernel_end
        );
        allocator
    }

    /// Returns (used, total) frame counts.
    pub fn stats(&self) -> (usize, usize) {
        (self.total - self.free, self.total)
    }

    fn take(&mut self, idx: usize) -> PhysFrame {
        self.bitmap[idx / 64] |= 1u64 << (idx % 64);
        self.free -= 1;
        PhysFrame::containing_address(PhysAddr::new(idx as u64 * 4096))
    }

    /// Allocate `count` physically contiguous frames (for DMA buffers).
    pub fn allocate_contiguous(&mut self, count: usize) -> Option<PhysFrame> {
        let mut run = 0;
        for idx in 0..MAX_FRAMES {
            if self.bitmap[idx / 64] & (1u64 << (idx % 64)) == 0 {
                run += 1;
                if run == count {
                    let first = idx + 1 - count;
                    for i in first..=idx {
                        self.take(i);
                    }
                    return Some(PhysFrame::containing_address(PhysAddr::new(first as u64 * 4096)));
                }
            } else {
                run = 0;
            }
        }
        None
    }
}

unsafe impl FrameAllocator<Size4KiB> for BitmapFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        let words = self.bitmap.len();
        for i in 0..words {
            let w = (self.next + i) % words;
            if self.bitmap[w] != u64::MAX {
                let bit = (!self.bitmap[w]).trailing_zeros() as usize;
                self.next = w;
                return Some(self.take(w * 64 + bit));
            }
        }
        None
    }
}

impl FrameDeallocator<Size4KiB> for BitmapFrameAllocator {
    unsafe fn deallocate_frame(&mut self, frame: PhysFrame) {
        let idx = (frame.start_address().as_u64() / 4096) as usize;
        if idx >= MAX_FRAMES || self.bitmap[idx / 64] & (1u64 << (idx % 64)) == 0 {
            crate::serial_println!("MEMORY: double free of frame {:#x} ignored", frame.start_address().as_u64());
            return;
        }
        self.bitmap[idx / 64] &= !(1u64 << (idx % 64));
        self.free += 1;
    }
}

/// Run `f` with the frame allocator locked and interrupts off. Page faults
/// allocate frames with interrupts off, so the lock must never be held by code
/// that a timer interrupt can preempt on the same CPU.
fn frames<R>(f: impl FnOnce(&mut BitmapFrameAllocator) -> R) -> Option<R> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        GLOBAL_FRAME_ALLOCATOR.lock().as_mut().map(f)
    })
}

/// Allocate one zeroed frame and return its physical address.
pub fn alloc_zeroed_frame() -> Option<u64> {
    let frame = frames(|fa| fa.allocate_frame())??;
    let phys = frame.start_address().as_u64();
    unsafe { core::ptr::write_bytes(phys_to_virt(phys), 0, 4096); }
    Some(phys)
}

/// Return a frame obtained from `alloc_zeroed_frame` (or the global allocator).
pub fn free_frame(phys: u64) {
    frames(|fa| unsafe { fa.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(phys))) });
}

fn frame_refs() -> &'static mut [u16; MAX_FRAMES] {
    unsafe { &mut *core::ptr::addr_of_mut!(FRAME_REFS) }
}

/// Allocate a zeroed frame for a user page, with one reference.
pub fn alloc_user_frame() -> Option<u64> {
    let phys = alloc_zeroed_frame()?;
    frames(|_| frame_refs()[(phys / 4096) as usize] = 1); // the lock serializes refcounts
    Some(phys)
}

/// Add a user mapping of `phys` (it is now shared copy-on-write).
pub fn share_user_frame(phys: u64) {
    frames(|_| {
        let r = &mut frame_refs()[(phys / 4096) as usize];
        *r = r.checked_add(1).expect("frame reference count overflow");
    });
}

/// Number of user mappings of `phys`.
pub fn user_frame_refs(phys: u64) -> u16 {
    frames(|_| frame_refs()[(phys / 4096) as usize]).unwrap_or(0)
}

/// Drop one user mapping of `phys`; the frame is freed with the last one.
pub fn release_user_frame(phys: u64) {
    frames(|fa| {
        let r = &mut frame_refs()[(phys / 4096) as usize];
        if *r > 1 {
            *r -= 1;
        } else {
            *r = 0;
            unsafe { fa.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(phys))); }
        }
    });
}

/// Returns (used, total) physical frame counts.
pub fn frame_stats() -> (usize, usize) {
    frames(|fa| fa.stats()).unwrap_or((0, 0))
}

/// Kernel pointer to a physical address (valid below PHYS_LIMIT via the identity map).
pub fn phys_to_virt(phys: u64) -> *mut u8 {
    debug_assert!(phys < PHYS_LIMIT);
    phys as *mut u8
}

use x86_64::structures::paging::PageTable;

/// Returns a mutable reference to the active level 4 page table.
///
/// # Safety
/// The caller must guarantee that the level 4 table is recursively mapped to index 511.
pub unsafe fn active_level_4_table() -> &'static mut PageTable {
    let ptr = 0xFFFF_FFFF_FFFF_F000 as *mut PageTable;
    unsafe { &mut *ptr }
}

/// Dynamically identity maps a contiguous physical region. Used primarily by ACPI/APIC.
pub fn map_identity_region(start_phys: u64, end_phys: u64) {
    use x86_64::structures::paging::{Page, PhysFrame, Mapper, PageTableFlags};
    use x86_64::{VirtAddr, PhysAddr};

    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut mapper_guard = GLOBAL_MAPPER.lock();
        let mut frame_alloc_guard = GLOBAL_FRAME_ALLOCATOR.lock();

        if let (Some(mapper), Some(frame_alloc)) = (mapper_guard.as_mut(), frame_alloc_guard.as_mut()) {
            for addr in (start_phys..end_phys).step_by(4096) {
                let page: Page<x86_64::structures::paging::Size4KiB> = Page::containing_address(VirtAddr::new(addr));
                let frame = PhysFrame::containing_address(PhysAddr::new(addr));
                let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_CACHE;

                // map_to might return an error if already mapped, which is fine to ignore for identity
                unsafe {
                    if let Ok(mapper_result) = mapper.map_to(page, frame, flags, frame_alloc) {
                        mapper_result.flush();
                    }
                }
            }
        } else {
            crate::serial_println!("CRITICAL ERROR: Unable to identity map {:#X}. Mapper not initialized!", start_phys);
        }
    });
}
