use alloc::sync::Arc;
use alloc::collections::VecDeque;
use spin::Mutex;

/// An entry in a process's file descriptor table. Cloning a descriptor (fork,
/// spawn, dup2) shares the underlying open file, like a POSIX open file
/// description.
#[derive(Clone)]
pub enum FileDescriptor {
    StandardInput,
    StandardOutput,
    StandardError,
    PipeRead(PipeEnd),
    PipeWrite(PipeEnd),
    /// Opened for writing: contents are buffered and written back when the last
    /// reference is closed.
    File(Arc<Mutex<FileState>>),
    /// Opened read-only: streamed from disk on demand.
    ReadOnly(Arc<Mutex<ReadHandle>>),
    /// A TCP socket
    Socket(Arc<crate::net::socket::Socket>),
}

pub struct FileState {
    pub data: alloc::vec::Vec<u8>,
    pub offset: usize,
    /// Absolute path, so write-back does not depend on the closer's cwd
    pub name: alloc::string::String,
    pub creds: crate::fs::Creds,
    pub dirty: bool,
}

impl Drop for FileState {
    fn drop(&mut self) {
        if self.dirty && !crate::fs::write_file_as(&self.name, &self.data, self.creds) {
            crate::serial_println!("IPC: failed to write back '{}'", self.name);
        }
    }
}

pub struct ReadHandle {
    pub file: Arc<dyn crate::fs::OpenFile>,
    pub offset: u64,
}

pub struct Pipe {
    pub buffer: VecDeque<u8>,
    pub max_size: usize,
    /// Number of open read / write ends (across all processes)
    pub readers: usize,
    pub writers: usize,
}

/// One end of a pipe. Ends are reference counted so that readers see EOF once
/// every write end is closed, and writers get an error once no reader is left.
pub struct PipeEnd {
    pub pipe: Arc<Mutex<Pipe>>,
    is_writer: bool,
}

impl PipeEnd {
    fn new(pipe: Arc<Mutex<Pipe>>, is_writer: bool) -> Self {
        {
            let mut p = pipe.lock();
            if is_writer { p.writers += 1 } else { p.readers += 1 }
        }
        PipeEnd { pipe, is_writer }
    }
}

impl Clone for PipeEnd {
    fn clone(&self) -> Self {
        PipeEnd::new(self.pipe.clone(), self.is_writer)
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        {
            let mut p = self.pipe.lock();
            if self.is_writer { p.writers -= 1 } else { p.readers -= 1 }
        }
        // Wake processes blocked on this pipe so they can observe EOF / EPIPE
        crate::process::wake_blocked();
    }
}

pub fn create_pipe() -> (FileDescriptor, FileDescriptor) {
    let pipe = Arc::new(Mutex::new(Pipe {
        buffer: VecDeque::with_capacity(4096),
        max_size: 4096,
        readers: 0,
        writers: 0,
    }));
    (
        FileDescriptor::PipeRead(PipeEnd::new(pipe.clone(), false)),
        FileDescriptor::PipeWrite(PipeEnd::new(pipe, true)),
    )
}
