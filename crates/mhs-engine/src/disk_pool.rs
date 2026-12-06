use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use bytes::{Bytes, BytesMut};
use mhs_core::error::{MhsError, MhsResult};
use mhs_win32::SparsePartFile;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::map_win32;

/// Default bounded disk pool queue depth (`128` in-flight operations, e.g. `<= 32 MiB` at 256 KiB/chunk).
pub const DEFAULT_DISK_QUEUE_CAPACITY: usize = 128;

/// Target chunk size (`256 KiB`) buffered per segment before dispatching to [`OverlappedDiskPool`].
pub const DISK_WRITE_CHUNK_BYTES: usize = 256 * 1024;

enum DiskOp {
    OpenOrCreate {
        path: PathBuf,
        total_len: Option<u64>,
        enable_sparse: bool,
        reply: oneshot::Sender<MhsResult<Arc<SparsePartFile>>>,
    },
    WriteBytes {
        file: Arc<SparsePartFile>,
        offset: u64,
        data: Bytes,
        reply: oneshot::Sender<MhsResult<()>>,
    },
    WriteReusable {
        file: Arc<SparsePartFile>,
        offset: u64,
        buf: BytesMut,
        reply: oneshot::Sender<MhsResult<BytesMut>>,
    },
    ReadExact {
        file: Arc<SparsePartFile>,
        offset: u64,
        len: usize,
        reply: oneshot::Sender<MhsResult<Vec<u8>>>,
    },
    SetLen {
        file: Arc<SparsePartFile>,
        len: u64,
        reply: oneshot::Sender<MhsResult<()>>,
    },
    FlushAll {
        file: Arc<SparsePartFile>,
        reply: oneshot::Sender<MhsResult<()>>,
    },
    ComputeSha256AndLen {
        file: Arc<SparsePartFile>,
        reply: oneshot::Sender<MhsResult<(String, u64)>>,
    },
}

struct QueuedTask {
    op: DiskOp,
    _permit: OwnedSemaphorePermit,
}

struct SharedQueue {
    tasks: VecDeque<QueuedTask>,
    closed: bool,
}

/// Bounded dedicated OS-thread I/O pool performing Win32 `FILE_FLAG_OVERLAPPED` reads, writes,
/// sparse truncation, and SHA-256 verification against [`SparsePartFile`] so Tokio async network
/// tasks never stall on NTFS metadata flushes.
pub struct OverlappedDiskPool {
    queue: Arc<Mutex<SharedQueue>>,
    cv: Arc<Condvar>,
    permits: Arc<Semaphore>,
    workers: Vec<JoinHandle<()>>,
    worker_count: usize,
}

impl OverlappedDiskPool {
    /// Creates an [`OverlappedDiskPool`] with `worker_count` OS threads (`1..=16`) and
    /// bounded backpressure capacity `queue_capacity`.
    pub fn new(worker_count: usize, queue_capacity: usize) -> MhsResult<Self> {
        let count = worker_count.clamp(1, 16);
        let cap = queue_capacity.max(1);
        let queue = Arc::new(Mutex::new(SharedQueue {
            tasks: VecDeque::with_capacity(cap.min(256)),
            closed: false,
        }));
        let cv = Arc::new(Condvar::new());
        let permits = Arc::new(Semaphore::new(cap));

        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let q = queue.clone();
            let c = cv.clone();
            match std::thread::Builder::new()
                .name(format!("mhs-disk-{idx}"))
                .spawn(move || worker_loop(&q, &c))
            {
                Ok(handle) => workers.push(handle),
                Err(e) => {
                    {
                        let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                        guard.closed = true;
                    }
                    permits.close();
                    cv.notify_all();
                    for handle in workers.drain(..) {
                        let _ = handle.join();
                    }
                    return Err(MhsError::Internal(format!(
                        "failed to spawn disk worker {idx}: {e}"
                    )));
                }
            }
        }

        Ok(Self {
            queue,
            cv,
            permits,
            workers,
            worker_count: count,
        })
    }

    /// Creates an [`OverlappedDiskPool`] sized to `4..=8` dedicated worker threads.
    pub fn default_pool() -> MhsResult<Self> {
        let count = std::thread::available_parallelism()
            .map(|n| n.get().clamp(4, 8))
            .unwrap_or(4);
        Self::new(count, DEFAULT_DISK_QUEUE_CAPACITY)
    }

    /// Returns the number of dedicated disk worker threads.
    pub fn worker_count(&self) -> usize {
        self.worker_count
    }

    async fn submit<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<MhsResult<T>>) -> DiskOp,
    ) -> MhsResult<T> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| MhsError::Internal("disk pool shut down".into()))?;

        let (tx, rx) = oneshot::channel();
        let task = QueuedTask {
            op: build(tx),
            _permit: permit,
        };

        {
            let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err(MhsError::Internal("disk pool shut down".into()));
            }
            guard.tasks.push_back(task);
        }
        self.cv.notify_one();

        rx.await
            .map_err(|_| MhsError::Internal("disk pool worker dropped reply".into()))?
    }

    /// Opens or creates a [`SparsePartFile`] on the disk pool.
    pub async fn open_or_create(
        &self,
        path: PathBuf,
        total_len: Option<u64>,
        enable_sparse: bool,
    ) -> MhsResult<Arc<SparsePartFile>> {
        self.submit(|reply| DiskOp::OpenOrCreate {
            path,
            total_len,
            enable_sparse,
            reply,
        })
        .await
    }

    /// Writes `data` at `offset` via `SparsePartFile::write_all_at`, resolving only after the
    /// overlapped OS write completes.
    pub async fn write_at(
        &self,
        file: Arc<SparsePartFile>,
        offset: u64,
        data: Bytes,
    ) -> MhsResult<()> {
        self.submit(|reply| DiskOp::WriteBytes {
            file,
            offset,
            data,
            reply,
        })
        .await
    }

    /// Submits `buf` for overlapped write at `offset` and returns a completion receiver so the
    /// caller can continue reading the next network chunk while the disk thread writes in parallel.
    pub async fn start_write_reusable_at(
        &self,
        file: Arc<SparsePartFile>,
        offset: u64,
        buf: BytesMut,
    ) -> MhsResult<oneshot::Receiver<MhsResult<BytesMut>>> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| MhsError::Internal("disk pool shut down".into()))?;

        let (tx, rx) = oneshot::channel();
        let task = QueuedTask {
            op: DiskOp::WriteReusable {
                file,
                offset,
                buf,
                reply: tx,
            },
            _permit: permit,
        };

        {
            let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err(MhsError::Internal("disk pool shut down".into()));
            }
            guard.tasks.push_back(task);
        }
        self.cv.notify_one();
        Ok(rx)
    }

    /// Writes `buf` at `offset` via `SparsePartFile::write_all_at`, clears `buf`, and returns the
    /// exact backing allocation so network segment workers avoid heap reallocations.
    pub async fn write_reusable_at(
        &self,
        file: Arc<SparsePartFile>,
        offset: u64,
        buf: BytesMut,
    ) -> MhsResult<BytesMut> {
        let rx = self.start_write_reusable_at(file, offset, buf).await?;
        rx.await
            .map_err(|_| MhsError::Internal("disk pool worker dropped reply".into()))?
    }

    /// Reads up to `len` bytes starting at `offset` via `SparsePartFile::read_exact_at`.
    pub async fn read_exact_at(
        &self,
        file: Arc<SparsePartFile>,
        offset: u64,
        len: usize,
    ) -> MhsResult<Vec<u8>> {
        self.submit(|reply| DiskOp::ReadExact {
            file,
            offset,
            len,
            reply,
        })
        .await
    }

    /// Sets the logical end-of-file length on `file` atomically via `SetFileInformationByHandle`.
    pub async fn set_len(&self, file: Arc<SparsePartFile>, len: u64) -> MhsResult<()> {
        self.submit(|reply| DiskOp::SetLen { file, len, reply })
            .await
    }

    /// Flushes all file buffers and metadata to disk via `FlushFileBuffers`.
    pub async fn flush_all(&self, file: Arc<SparsePartFile>) -> MhsResult<()> {
        self.submit(|reply| DiskOp::FlushAll { file, reply }).await
    }

    /// Streams the file via overlapped reads on the disk pool to compute lowercase SHA-256 hex and length.
    pub async fn compute_sha256_and_len(
        &self,
        file: Arc<SparsePartFile>,
    ) -> MhsResult<(String, u64)> {
        self.submit(|reply| DiskOp::ComputeSha256AndLen { file, reply })
            .await
    }
}

impl Drop for OverlappedDiskPool {
    fn drop(&mut self) {
        {
            let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
        }
        self.permits.close();
        self.cv.notify_all();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(queue: &Mutex<SharedQueue>, cv: &Condvar) {
    loop {
        let task = {
            let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(t) = guard.tasks.pop_front() {
                    break t;
                }
                if guard.closed {
                    return;
                }
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        execute_disk_task(task);
    }
}

fn execute_disk_task(task: QueuedTask) {
    let QueuedTask { op, _permit } = task;
    match op {
        DiskOp::OpenOrCreate {
            path,
            total_len,
            enable_sparse,
            reply,
        } => {
            let res = SparsePartFile::open_or_create(&path, total_len, enable_sparse)
                .map(Arc::new)
                .map_err(map_win32);
            let _ = reply.send(res);
        }
        DiskOp::WriteBytes {
            file,
            offset,
            data,
            reply,
        } => {
            let res = file.write_all_at(offset, &data).map_err(map_win32);
            drop(data);
            let _ = reply.send(res);
        }
        DiskOp::WriteReusable {
            file,
            offset,
            mut buf,
            reply,
        } => {
            let res = match file.write_all_at(offset, &buf) {
                Ok(()) => {
                    buf.clear();
                    Ok(buf)
                }
                Err(e) => Err(map_win32(e)),
            };
            let _ = reply.send(res);
        }
        DiskOp::ReadExact {
            file,
            offset,
            len,
            reply,
        } => {
            let mut buf = vec![0u8; len];
            let res = file
                .read_exact_at(offset, &mut buf)
                .map(|n| {
                    buf.truncate(n);
                    buf
                })
                .map_err(map_win32);
            let _ = reply.send(res);
        }
        DiskOp::SetLen { file, len, reply } => {
            let res = file.set_len(len).map_err(map_win32);
            let _ = reply.send(res);
        }
        DiskOp::FlushAll { file, reply } => {
            let res = file.flush_all().map_err(map_win32);
            let _ = reply.send(res);
        }
        DiskOp::ComputeSha256AndLen { file, reply } => {
            let res = compute_sparse_sha256(&file);
            let _ = reply.send(res);
        }
    }
}

fn compute_sparse_sha256(file: &SparsePartFile) -> MhsResult<(String, u64)> {
    let total_len = file.len().map_err(map_win32)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut offset = 0u64;
    while offset < total_len {
        let want = ((total_len - offset) as usize).min(buf.len());
        let got = file
            .read_exact_at(offset, &mut buf[..want])
            .map_err(map_win32)?;
        if got == 0 {
            break;
        }
        hasher.update(&buf[..got]);
        offset = offset.saturating_add(got as u64);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    Ok((hex, offset))
}
