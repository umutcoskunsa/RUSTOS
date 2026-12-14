/// User address spaces.
///
/// Every process has its own PML4. All kernel entries are shared with the boot
/// PML4 (they point at the same lower-level tables), slot 511 is the recursive
/// mapping, and slot 1 (0x80_0000_0000 .. 0x100_0000_0000) is private to the
/// process and holds everything user mode can touch: the ELF image, heap/mmap
/// region and stack.
///
/// Page tables are edited through the 1GB identity map (see memory::PHYS_LIMIT),
/// so these functions work on any address space without switching CR3. Callers
/// that change the *active* address space must flush the TLB (`flush_page`).
///
/// User pages are reference counted (memory::FRAME_REFS): fork shares every page
/// read-only with the COW bit set, and the first write breaks the sharing.
use x86_64::structures::paging::{PageTable, PageTableFlags, page_table::PageTableEntry};
use x86_64::PhysAddr;
use crate::memory::{alloc_zeroed_frame, alloc_user_frame, free_frame, phys_to_virt, KERNEL_PML4};

const USER_PML4_SLOT: usize = 1;
const RECURSIVE_SLOT: usize = 511;

/// Software-defined PTE bit: page is shared copy-on-write (and mapped read-only).
pub const COW: PageTableFlags = PageTableFlags::BIT_9;

pub const USER_BASE: u64 = 0x80_0000_0000;
pub const USER_END:  u64 = 0x100_0000_0000;

/// ELF images are linked at USER_BASE (see user/linker.ld).
/// The stack grows down from USER_STACK_TOP; pages are allocated on first touch
/// anywhere in the USER_STACK_MAX region below it.
pub const USER_STACK_TOP: u64 = 0x80_8000_0000;
pub const USER_STACK_MAX: u64 = 8 * 1024 * 1024;
/// The heap (brk) grows up from here, up to USER_MMAP_BASE.
pub const USER_HEAP_BASE: u64 = 0x90_0000_0000;
/// Anonymous mmaps grow up from here, up to USER_END. Kept apart from the brk
/// heap so that malloc's view of the break never overlaps an mmap.
pub const USER_MMAP_BASE: u64 = 0xA0_0000_0000;

const USER_FLAGS: PageTableFlags = PageTableFlags::PRESENT
    .union(PageTableFlags::WRITABLE)
    .union(PageTableFlags::USER_ACCESSIBLE);

#[derive(Debug)]
pub enum VmError {
    OutOfMemory,
    NotUserAddress,
    NotMapped,
}

fn table(phys: u64) -> &'static mut PageTable {
    unsafe { &mut *(phys_to_virt(phys) as *mut PageTable) }
}

fn index(virt: u64, level: u32) -> usize {
    ((virt >> (12 + 9 * (level - 1))) & 0x1FF) as usize
}

pub fn is_user_range(virt: u64, len: u64) -> bool {
    virt >= USER_BASE && virt.checked_add(len).map_or(false, |end| end <= USER_END)
}

/// Invalidate one page in this CPU's TLB.
pub fn flush_page(virt: u64) {
    x86_64::instructions::tlb::flush(x86_64::VirtAddr::new(virt));
}

/// Create a new address space: kernel mappings shared, user slot empty.
/// Returns the physical address of the new PML4.
pub fn new_address_space() -> Result<u64, VmError> {
    let pml4 = alloc_zeroed_frame().ok_or(VmError::OutOfMemory)?;
    let kernel = table(KERNEL_PML4);
    let new = table(pml4);
    for i in 0..512 {
        if i != USER_PML4_SLOT && i != RECURSIVE_SLOT {
            new[i] = kernel[i].clone();
        }
    }
    new[RECURSIVE_SLOT].set_addr(PhysAddr::new(pml4), PageTableFlags::PRESENT | PageTableFlags::WRITABLE);
    Ok(pml4)
}

/// The level-1 entry for `virt`, creating the intermediate tables if `create`.
fn leaf_entry(pml4: u64, virt: u64, create: bool) -> Result<&'static mut PageTableEntry, VmError> {
    if !is_user_range(virt, 1) {
        return Err(VmError::NotUserAddress);
    }
    let mut table_phys = pml4;
    for level in (2..=4).rev() {
        let entry = &mut table(table_phys)[index(virt, level)];
        if entry.is_unused() {
            if !create { return Err(VmError::NotMapped); }
            let next = alloc_zeroed_frame().ok_or(VmError::OutOfMemory)?;
            entry.set_addr(PhysAddr::new(next), USER_FLAGS);
        }
        table_phys = entry.addr().as_u64();
    }
    Ok(&mut table(table_phys)[index(virt, 1)])
}

/// The current mapping of `virt` (physical frame, flags), if any.
pub fn lookup(pml4: u64, virt: u64) -> Option<(u64, PageTableFlags)> {
    let entry = leaf_entry(pml4, virt, false).ok()?;
    if entry.is_unused() { return None; }
    Some((entry.addr().as_u64(), entry.flags()))
}

/// Map `virt` to a freshly allocated zeroed frame, unless it is already mapped.
/// Returns the physical address of the page backing `virt`.
pub fn ensure_user_page(pml4: u64, virt: u64) -> Result<u64, VmError> {
    let entry = leaf_entry(pml4, virt, true)?;
    if entry.is_unused() {
        let frame = alloc_user_frame().ok_or(VmError::OutOfMemory)?;
        entry.set_addr(PhysAddr::new(frame), USER_FLAGS);
    }
    Ok(entry.addr().as_u64())
}

/// Map every page in [start, start+len) (allocating zeroed frames as needed).
pub fn ensure_user_range(pml4: u64, start: u64, len: u64) -> Result<(), VmError> {
    if len == 0 { return Ok(()); }
    if !is_user_range(start, len) {
        return Err(VmError::NotUserAddress);
    }
    let mut page = start & !0xFFF;
    while page < start + len {
        ensure_user_page(pml4, page)?;
        page += 4096;
    }
    Ok(())
}

/// Map an already-filled user frame (one reference, owned by this mapping) at an
/// unmapped address.
pub fn map_user_frame(pml4: u64, virt: u64, frame: u64) -> Result<(), VmError> {
    let entry = leaf_entry(pml4, virt, true)?;
    if !entry.is_unused() {
        crate::memory::release_user_frame(frame);
        return Ok(()); // already mapped: keep the existing page
    }
    entry.set_addr(PhysAddr::new(frame), USER_FLAGS);
    Ok(())
}

/// Give the writer of a copy-on-write page its own writable copy (or, if it is
/// the last user of the frame, just make it writable again).
pub fn break_cow(pml4: u64, virt: u64) -> Result<(), VmError> {
    let entry = leaf_entry(pml4, virt, false)?;
    if entry.is_unused() { return Err(VmError::NotMapped); }
    let old = entry.addr().as_u64();
    if crate::memory::user_frame_refs(old) > 1 {
        let copy = alloc_user_frame().ok_or(VmError::OutOfMemory)?;
        unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(old), phys_to_virt(copy), 4096); }
        entry.set_addr(PhysAddr::new(copy), USER_FLAGS);
        crate::memory::release_user_frame(old);
    } else {
        entry.set_flags(USER_FLAGS);
    }
    Ok(())
}

/// Translate a user virtual address in `pml4` to a physical address.
pub fn translate(pml4: u64, virt: u64) -> Option<u64> {
    lookup(pml4, virt).map(|(frame, _)| frame + (virt & 0xFFF))
}

/// Copy `data` into already-mapped user memory of the address space `pml4`.
/// Writes straight to the frames, so it must only be used on pages that are
/// not shared (e.g. while building a new image).
pub fn copy_to_user(pml4: u64, mut virt: u64, mut data: &[u8]) -> Result<(), VmError> {
    while !data.is_empty() {
        let phys = translate(pml4, virt).ok_or(VmError::NotMapped)?;
        let chunk = core::cmp::min(data.len(), (4096 - (virt & 0xFFF)) as usize);
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), phys_to_virt(phys), chunk); }
        data = &data[chunk..];
        virt += chunk as u64;
    }
    Ok(())
}

/// Unmap every page in [start, end), dropping their frames. Page tables stay.
/// The caller flushes the TLB if `pml4` is active.
pub fn unmap_range(pml4: u64, start: u64, end: u64) {
    let mut page = start & !0xFFF;
    while page < end {
        if let Ok(entry) = leaf_entry(pml4, page, false) {
            if !entry.is_unused() {
                crate::memory::release_user_frame(entry.addr().as_u64());
                entry.set_unused();
            }
        }
        page += 4096;
    }
}

/// Free every page and page table in the user slot of `pml4`, then the PML4 itself.
/// The address space must not be active on any CPU.
pub fn free_address_space(pml4: u64) {
    if pml4 == KERNEL_PML4 { return; }
    let entry = &mut table(pml4)[USER_PML4_SLOT];
    if !entry.is_unused() {
        free_table(entry.addr().as_u64(), 3);
        entry.set_unused();
    }
    free_frame(pml4);
}

fn free_table(table_phys: u64, level: u32) {
    for entry in table(table_phys).iter_mut() {
        if entry.is_unused() { continue; }
        if level > 1 {
            free_table(entry.addr().as_u64(), level - 1);
        } else {
            crate::memory::release_user_frame(entry.addr().as_u64());
        }
        entry.set_unused();
    }
    free_frame(table_phys);
}

/// Share the user slot of `src_pml4` with the (empty) user slot of `dst_pml4`
/// for fork: page tables are copied, pages are not. Every page becomes
/// read-only + COW in both spaces. The caller flushes the TLB for `src_pml4`.
/// On failure the caller frees `dst_pml4`.
pub fn share_user_space(src_pml4: u64, dst_pml4: u64) -> Result<(), VmError> {
    let src = &table(src_pml4)[USER_PML4_SLOT];
    if src.is_unused() { return Ok(()); }
    let flags = src.flags();
    let copy = share_table(src.addr().as_u64(), 3)?;
    table(dst_pml4)[USER_PML4_SLOT].set_addr(PhysAddr::new(copy), flags);
    Ok(())
}

fn share_table(src_phys: u64, level: u32) -> Result<u64, VmError> {
    let dst_phys = alloc_zeroed_frame().ok_or(VmError::OutOfMemory)?;
    for i in 0..512 {
        let src_entry = &mut table(src_phys)[i];
        if src_entry.is_unused() { continue; }
        if level > 1 {
            match share_table(src_entry.addr().as_u64(), level - 1) {
                Ok(child) => table(dst_phys)[i].set_addr(PhysAddr::new(child), src_entry.flags()),
                Err(e) => {
                    free_table(dst_phys, level);
                    return Err(e);
                }
            }
        } else {
            let mut flags = src_entry.flags();
            if flags.contains(PageTableFlags::WRITABLE) || flags.contains(COW) {
                flags.remove(PageTableFlags::WRITABLE);
                flags.insert(COW);
                src_entry.set_flags(flags);
            }
            crate::memory::share_user_frame(src_entry.addr().as_u64());
            table(dst_phys)[i].set_addr(src_entry.addr(), flags);
        }
    }
    Ok(dst_phys)
}
