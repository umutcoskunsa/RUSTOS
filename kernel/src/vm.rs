/// User address spaces.
///
/// Every process has its own PML4. All kernel entries are shared with the boot
/// PML4 (they point at the same lower-level tables), slot 511 is the recursive
/// mapping, and slot 1 (0x80_0000_0000 .. 0x100_0000_0000) is private to the
/// process and holds everything user mode can touch: the ELF image, heap/mmap
/// region and stack.
///
/// Page tables are edited through the 1GB identity map (see memory::PHYS_LIMIT),
/// so these functions work on any address space without switching CR3.
use x86_64::structures::paging::{PageTable, PageTableFlags};
use x86_64::PhysAddr;
use crate::memory::{alloc_zeroed_frame, free_frame, phys_to_virt, KERNEL_PML4};

const USER_PML4_SLOT: usize = 1;
const RECURSIVE_SLOT: usize = 511;

pub const USER_BASE: u64 = 0x80_0000_0000;
pub const USER_END:  u64 = 0x100_0000_0000;

/// ELF images are linked at USER_BASE (see user/linker.ld).
/// The stack grows down from USER_STACK_TOP.
pub const USER_STACK_TOP: u64 = 0x80_8000_0000;
pub const USER_STACK_SIZE: u64 = 1024 * 1024;
/// The heap (brk) grows up from here, up to USER_MMAP_BASE.
pub const USER_HEAP_BASE: u64 = 0x90_0000_0000;
/// Anonymous mmaps grow up from here, up to USER_END. Kept apart from the brk
/// heap so that malloc's view of the break never overlaps an mmap.
pub const USER_MMAP_BASE: u64 = 0xA0_0000_0000;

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

/// Map `virt` to a freshly allocated zeroed frame, unless it is already mapped.
/// Returns the physical address of the page backing `virt`.
pub fn ensure_user_page(pml4: u64, virt: u64) -> Result<u64, VmError> {
    if !is_user_range(virt, 1) {
        return Err(VmError::NotUserAddress);
    }
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

    let mut table_phys = pml4;
    for level in (2..=4).rev() {
        let entry = &mut table(table_phys)[index(virt, level)];
        if entry.is_unused() {
            let next = alloc_zeroed_frame().ok_or(VmError::OutOfMemory)?;
            entry.set_addr(PhysAddr::new(next), flags);
        }
        table_phys = entry.addr().as_u64();
    }

    let entry = &mut table(table_phys)[index(virt, 1)];
    if entry.is_unused() {
        let frame = alloc_zeroed_frame().ok_or(VmError::OutOfMemory)?;
        entry.set_addr(PhysAddr::new(frame), flags);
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

/// Translate a user virtual address in `pml4` to a physical address.
pub fn translate(pml4: u64, virt: u64) -> Option<u64> {
    if !is_user_range(virt, 1) { return None; }
    let mut table_phys = pml4;
    for level in (1..=4).rev() {
        let entry = &table(table_phys)[index(virt, level)];
        if entry.is_unused() { return None; }
        table_phys = entry.addr().as_u64();
    }
    Some(table_phys + (virt & 0xFFF))
}

/// Copy `data` into already-mapped user memory of the address space `pml4`.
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
            free_frame(entry.addr().as_u64());
        }
        entry.set_unused();
    }
    free_frame(table_phys);
}

/// Deep-copy the user slot of `src_pml4` into the (empty) user slot of `dst_pml4`.
/// Used by fork. On failure the caller frees `dst_pml4`.
pub fn clone_user_space(src_pml4: u64, dst_pml4: u64) -> Result<(), VmError> {
    let src = &table(src_pml4)[USER_PML4_SLOT];
    if src.is_unused() { return Ok(()); }
    let flags = src.flags();
    let copy = clone_table(src.addr().as_u64(), 3)?;
    table(dst_pml4)[USER_PML4_SLOT].set_addr(PhysAddr::new(copy), flags);
    Ok(())
}

fn clone_table(src_phys: u64, level: u32) -> Result<u64, VmError> {
    let dst_phys = alloc_zeroed_frame().ok_or(VmError::OutOfMemory)?;
    for i in 0..512 {
        let src_entry = &table(src_phys)[i];
        if src_entry.is_unused() { continue; }
        let flags = src_entry.flags();
        let child = if level > 1 {
            clone_table(src_entry.addr().as_u64(), level - 1)
        } else {
            alloc_zeroed_frame().ok_or(VmError::OutOfMemory).map(|frame| {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        phys_to_virt(src_entry.addr().as_u64()), phys_to_virt(frame), 4096);
                }
                frame
            })
        };
        match child {
            Ok(phys) => table(dst_phys)[i].set_addr(PhysAddr::new(phys), flags),
            Err(e) => {
                // Release what was copied so far
                free_table(dst_phys, level);
                return Err(e);
            }
        }
    }
    Ok(dst_phys)
}
