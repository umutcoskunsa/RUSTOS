use alloc::vec::Vec;
use alloc::string::String;
use alloc::sync::Arc;
use spin::Mutex;
use alloc::collections::BTreeMap;
use lazy_static::lazy_static;

pub mod fat32;
pub mod ext2;

/// The identity a filesystem operation is performed as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Creds {
    pub uid: u16,
    pub gid: u16,
}

impl Creds {
    pub const ROOT: Creds = Creds { uid: 0, gid: 0 };
}

/// A file opened for reading. Reads go to the disk on demand instead of
/// loading the whole file into memory.
pub trait OpenFile: Send + Sync {
    fn size(&self) -> u64;
    /// Read up to `buf.len()` bytes at `offset`. Returns the number of bytes read
    /// (0 at end of file).
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize;
}

/// The VFS Trait that all filesystem drivers must implement.
pub trait FileSystem: Send + Sync {
    fn read_file(&self, path: &str, uid: u16, gid: u16) -> Option<Vec<u8>>;
    fn write_file(&self, path: &str, data: &[u8], uid: u16, gid: u16) -> bool;
    fn delete_file(&self, path: &str, uid: u16, gid: u16) -> bool;
    fn rename_file(&self, old_path: &str, new_path: &str, uid: u16, gid: u16) -> bool;
    fn list_dir(&self, path: &str, uid: u16, gid: u16) -> Vec<String>;
    fn create_dir(&self, path: &str, uid: u16, gid: u16) -> bool;
    fn create_symlink(&self, path: &str, target: &str, uid: u16, gid: u16) -> bool;
    fn chmod(&self, path: &str, mode: u16, uid: u16, gid: u16) -> bool;
    fn chown(&self, path: &str, new_uid: u16, new_gid: u16, uid: u16, gid: u16) -> bool;
    fn analyze_fragmentation(&self) -> String {
        String::from("Fragmentation analysis not supported on this filesystem.")
    }
    /// Open a file for streaming reads. Drivers that do not support it return
    /// None and the VFS falls back to reading the whole file.
    fn open_read(self: Arc<Self>, _path: &str, _uid: u16, _gid: u16) -> Option<Arc<dyn OpenFile>> {
        None
    }
    /// Whether `path` names a directory.
    fn is_dir(&self, path: &str, _uid: u16, _gid: u16) -> bool {
        path == "/"
    }
    /// Whether the caller may write `path` (checked when a file is opened for
    /// writing, since the data only reaches the disk when it is closed).
    fn can_write(&self, _path: &str, _uid: u16, _gid: u16) -> bool {
        true
    }
}

/// A whole file held in memory (fallback for drivers without `open_read`).
struct MemFile(Vec<u8>);

impl OpenFile for MemFile {
    fn size(&self) -> u64 { self.0.len() as u64 }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        let data = &self.0;
        if offset >= data.len() as u64 { return 0; }
        let start = offset as usize;
        let n = core::cmp::min(buf.len(), data.len() - start);
        buf[..n].copy_from_slice(&data[start..start + n]);
        n
    }
}

/// Identity and working directory of the kernel console (the code running as PID 0).
pub struct KernelContext {
    pub creds: Creds,
    pub cwd: String,
}

lazy_static! {
    /// Global registry of mounted filesystems.
    static ref MOUNTS: Mutex<BTreeMap<String, Arc<dyn FileSystem>>> = Mutex::new(BTreeMap::new());

    /// Used for filesystem calls made by the kernel console itself (no process).
    pub static ref KERNEL_CONTEXT: Mutex<KernelContext> =
        Mutex::new(KernelContext { creds: Creds::ROOT, cwd: String::from("/") });
}

/// Initialize the VFS and mount the boot partition.
pub fn init() {
    let mut mounts = MOUNTS.lock();

    // Mount root FAT32 (Still assuming Disk 0 for now)
    mounts.insert(String::from("/"), Arc::new(fat32::Fat32Fs::new()));
    crate::serial_println!("VFS: Root filesystem (FAT32) mounted at /");

    // Try to mount ext2 from Disk 1
    // 1. Try to read MBR
    if let Some(mbr) = crate::disk::mbr::MBR::read(1) {
        crate::serial_println!("VFS: MBR detected on Disk 1. Scanning partitions...");
        for (i, part) in mbr.partitions.iter().enumerate() {
            let lba_start = part.lba_start;
            let sys_id = part.sys_id;
            if sys_id == 0x83 { // Linux / Ext2
                crate::serial_println!("VFS: Found Ext2 partition at LBA {} (Part {})", lba_start, i);
                if let Some(ext2_fs) = ext2::Ext2Fs::try_new(1, lba_start) {
                    mounts.insert(String::from("/data"), Arc::new(ext2_fs));
                    crate::serial_println!("VFS: Data filesystem (ext2) mounted at /data");
                    return;
                }
            }
        }
    }

    // 2. Fallback: Try mounting whole disk (LBA 0)
    if let Some(ext2_fs) = ext2::Ext2Fs::try_new(1, 0) {
        mounts.insert(String::from("/data"), Arc::new(ext2_fs));
        crate::serial_println!("VFS: Data filesystem (ext2) mounted at /data (No MBR)");
    }
}

/// Credentials and working directory of whoever is calling: the current process
/// on this CPU, or the kernel console.
pub fn current_context() -> (Creds, String) {
    let pid = crate::gdt::get_per_cpu().current_pid;
    if pid != 0 {
        let found = x86_64::instructions::interrupts::without_interrupts(|| {
            crate::process::PROCESS_TABLE.lock().iter()
                .find(|p| p.pid == pid)
                .map(|p| (Creds { uid: p.uid, gid: p.gid }, p.cwd.clone()))
        });
        if let Some(ctx) = found {
            return ctx;
        }
    }
    let k = KERNEL_CONTEXT.lock();
    (k.creds, k.cwd.clone())
}

/// Make `path` absolute (relative to `cwd`) and normalize `.`, `..` and repeated slashes.
pub fn normalize(cwd: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let joined = if path.starts_with('/') { String::from(path) } else { alloc::format!("{}/{}", cwd, path) };
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => { parts.pop(); }
            p => parts.push(p),
        }
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    out
}

/// Absolute path of `path` for the current caller.
pub fn absolute(path: &str) -> String {
    let (_, cwd) = current_context();
    normalize(&cwd, path)
}

/// Find the mount for an absolute path and the path relative to that mount.
fn route(abs_path: &str) -> (Arc<dyn FileSystem>, String) {
    let mounts = MOUNTS.lock();

    // Longest mount prefix that matches on a path-component boundary
    let mut best_prefix = "/";
    for prefix in mounts.keys() {
        let matches = abs_path == prefix.as_str()
            || (abs_path.starts_with(prefix.as_str())
                && abs_path.as_bytes().get(prefix.len()) == Some(&b'/'));
        if matches && prefix.len() > best_prefix.len() {
            best_prefix = prefix.as_str();
        }
    }
    let fs = mounts.get(best_prefix).expect("Root FS not mounted").clone();

    let rel = abs_path[best_prefix.len()..].trim_start_matches('/');
    let rel = if rel.is_empty() { String::from("/") } else { String::from(rel) };
    (fs, rel)
}

/// Resolve `path` for the current caller: (filesystem, relative path, creds).
fn resolve(path: &str) -> (Arc<dyn FileSystem>, String, Creds) {
    let (creds, cwd) = current_context();
    let (fs, rel) = route(&normalize(&cwd, path));
    (fs, rel, creds)
}

/// Run a filesystem operation under the VFS lock with interrupts off. Drivers
/// update their on-disk metadata in several steps, so operations from different
/// CPUs must not interleave; interrupts stay off so a lock holder is never
/// preempted by a process that needs the same lock on this CPU.
fn fs_op<R>(f: impl FnOnce() -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let _guard = FS_LOCK.lock();
        f()
    })
}

static FS_LOCK: Mutex<()> = Mutex::new(());

// --- Public VFS API (paths are relative to the caller's cwd, checked with its creds) ---

pub fn read_file(path: &str) -> Option<Vec<u8>> {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.read_file(&rel, c.uid, c.gid)
    })
}

/// Open a file for streaming reads.
pub fn open_read(path: &str) -> Option<Arc<dyn OpenFile>> {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        if let Some(file) = fs.clone().open_read(&rel, c.uid, c.gid) {
            return Some(file);
        }
        let data = fs.read_file(&rel, c.uid, c.gid)?;
        Some(mem_file(data))
    })
}

/// An in-memory file (e.g. a snapshot of a file open for writing, for mmap).
pub fn mem_file(data: Vec<u8>) -> Arc<dyn OpenFile> {
    fs_op(|| {
        Arc::new(MemFile(data))
    })
}

pub fn write_file(path: &str, data: &[u8]) -> bool {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.write_file(&rel, data, c.uid, c.gid)
    })
}

/// Write an absolute path with explicit credentials (used when flushing open
/// files, which may happen outside the owning process's context).
pub fn write_file_as(abs_path: &str, data: &[u8], creds: Creds) -> bool {
    fs_op(|| {
        let (fs, rel) = route(abs_path);
        fs.write_file(&rel, data, creds.uid, creds.gid)
    })
}

pub fn delete_file(path: &str) -> bool {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.delete_file(&rel, c.uid, c.gid)
    })
}

pub fn rename_file(old_path: &str, new_path: &str) -> bool {
    fs_op(|| {
        let (creds, cwd) = current_context();
        let (fs, old_rel) = route(&normalize(&cwd, old_path));
        let (new_fs, new_rel) = route(&normalize(&cwd, new_path));
        if !Arc::ptr_eq(&fs, &new_fs) {
            return false; // no cross-filesystem renames
        }
        fs.rename_file(&old_rel, &new_rel, creds.uid, creds.gid)
    })
}

pub fn list_dir(path: &str) -> Vec<String> {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.list_dir(&rel, c.uid, c.gid)
    })
}

pub fn is_dir(path: &str) -> bool {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.is_dir(&rel, c.uid, c.gid)
    })
}

pub fn can_write(path: &str) -> bool {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.can_write(&rel, c.uid, c.gid)
    })
}

pub fn create_dir(path: &str) -> bool {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.create_dir(&rel, c.uid, c.gid)
    })
}

pub fn create_symlink(path: &str, target: &str) -> bool {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.create_symlink(&rel, target, c.uid, c.gid)
    })
}

pub fn chmod(path: &str, mode: u16) -> bool {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.chmod(&rel, mode, c.uid, c.gid)
    })
}

pub fn chown(path: &str, new_uid: u16, new_gid: u16) -> bool {
    fs_op(|| {
        let (fs, rel, c) = resolve(path);
        fs.chown(&rel, new_uid, new_gid, c.uid, c.gid)
    })
}

pub fn analyze_fragmentation(path: &str) -> String {
    fs_op(|| {
        let (fs, _, _) = resolve(path);
        fs.analyze_fragmentation()
    })
}

pub fn list_root() -> Vec<String> {
    list_dir("/")
}
