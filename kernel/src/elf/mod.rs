/// ELF64 binary parser - validates standard ELF executables and lists their
/// loadable segments. The process loader copies the segments into a new
/// address space (see process::build_image).
/// Supports: ET_EXEC (static executable), PT_LOAD segments, x86_64 only.
/// Does NOT support: dynamic linking (DT_INTERP), relocations, or 32-bit ELF.
use alloc::vec::Vec;

// ELF magic and constants
const ELF_MAGIC:   [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64:  u8  = 2;
const ELFDATA2LSB: u8  = 1;   // Little-endian
const EM_X86_64:   u16 = 62;  // 0x3E
const PT_LOAD:     u32 = 1;
const PT_INTERP:   u32 = 3;

/// ELF64 File Header (64 bytes)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Elf64Header {
    pub e_ident:      [u8; 16],
    pub e_type:       u16,
    pub e_machine:    u16,
    pub e_version:    u32,
    pub e_entry:      u64,
    pub e_phoff:      u64,
    pub e_shoff:      u64,
    pub e_flags:      u32,
    pub e_ehsize:     u16,
    pub e_phentsize:  u16,
    pub e_phnum:      u16,
    pub e_shentsize:  u16,
    pub e_shnum:      u16,
    pub e_shstrndx:   u16,
}

/// ELF64 Program Header (56 bytes)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Elf64ProgramHeader {
    pub p_type:   u32,
    pub p_flags:  u32,
    pub p_offset: u64,
    pub p_vaddr:  u64,
    pub p_paddr:  u64,
    pub p_filesz: u64,
    pub p_memsz:  u64,
    pub p_align:  u64,
}

/// Possible errors from ELF parsing
#[derive(Debug)]
pub enum ElfError {
    TooSmall,
    BadMagic,
    Not64Bit,
    NotLittleEndian,
    NotX86_64,
    DynamicNotSupported,
    BadProgramHeader,
    SegmentOutOfBounds,
}

/// A PT_LOAD segment: copy `filesz` bytes from `offset` in the file to `vaddr`,
/// then zero up to `memsz`.
pub struct Segment {
    pub vaddr:  u64,
    pub offset: u64,
    pub filesz: u64,
    pub memsz:  u64,
}

pub struct ElfInfo {
    pub entry: u64,
    pub segments: Vec<Segment>,
}

/// Validate an ELF64 executable and return its entry point and loadable segments.
pub fn parse(bytes: &[u8]) -> Result<ElfInfo, ElfError> {
    if bytes.len() < core::mem::size_of::<Elf64Header>() {
        return Err(ElfError::TooSmall);
    }
    // File buffers have no alignment guarantee, so read headers unaligned
    let hdr = unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Elf64Header) };

    if hdr.e_ident[..4] != ELF_MAGIC     { return Err(ElfError::BadMagic); }
    if hdr.e_ident[4] != ELFCLASS64      { return Err(ElfError::Not64Bit); }
    if hdr.e_ident[5] != ELFDATA2LSB     { return Err(ElfError::NotLittleEndian); }
    if hdr.e_machine != EM_X86_64        { return Err(ElfError::NotX86_64); }

    let ph_offset  = hdr.e_phoff as usize;
    let ph_entsize = hdr.e_phentsize as usize;
    let ph_count   = hdr.e_phnum as usize;

    if ph_entsize < core::mem::size_of::<Elf64ProgramHeader>() {
        return Err(ElfError::BadProgramHeader);
    }
    let ph_end = ph_entsize.checked_mul(ph_count).and_then(|n| n.checked_add(ph_offset));
    if ph_end.map_or(true, |end| end > bytes.len()) {
        return Err(ElfError::BadProgramHeader);
    }

    let mut segments = Vec::new();
    for i in 0..ph_count {
        let ph = unsafe {
            core::ptr::read_unaligned(bytes[ph_offset + i * ph_entsize..].as_ptr() as *const Elf64ProgramHeader)
        };
        match ph.p_type {
            // Reject dynamic executables (they need an interpreter / dynamic linker)
            PT_INTERP => return Err(ElfError::DynamicNotSupported),
            PT_LOAD => {
                let file_end = ph.p_offset.checked_add(ph.p_filesz);
                if file_end.map_or(true, |end| end > bytes.len() as u64) || ph.p_filesz > ph.p_memsz {
                    return Err(ElfError::SegmentOutOfBounds);
                }
                segments.push(Segment {
                    vaddr: ph.p_vaddr,
                    offset: ph.p_offset,
                    filesz: ph.p_filesz,
                    memsz: ph.p_memsz,
                });
            }
            _ => {}
        }
    }
    Ok(ElfInfo { entry: hdr.e_entry, segments })
}

/// Check if a byte slice starts with the ELF magic bytes.
/// Used by the shell to detect ELF vs flat binary without full parsing.
pub fn is_elf(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[..4] == ELF_MAGIC
}
