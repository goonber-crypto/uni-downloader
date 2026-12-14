//! Storage that keeps files the user did not pick off the disk (Task 2.2).
//!
//! librqbit 9.1 creates every file of a torrent when it starts, and a piece can cross
//! from a picked file into one that was not picked. Here a file that is not picked lives
//! in one hidden `.<info hash>.parts` file in the torrent's folder instead (qBittorrent
//! does the same), and appears on disk only once it is picked.

use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::IoSlice,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, RwLock, Weak},
};

use anyhow::Result;
use librqbit::{
    ManagedTorrentShared, TorrentMetadata,
    storage::{
        BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage,
        filesystem::{FilesystemStorageFactory, OurFileExt},
    },
};
use librqbit_core::{Id20, lengths::ValidPieceIndex};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where each torrent goes and which of its files are picked, set by the torrent engine
/// before librqbit opens the torrent.
#[derive(Default)]
pub struct Registry {
    plans: Mutex<HashMap<Id20, Plan>>,
    open: Mutex<HashMap<Id20, Weak<Files>>>,
}

#[derive(Clone)]
struct Plan {
    folder: PathBuf,
    /// `None` = every file.
    picked: Option<HashSet<usize>>,
}

impl Registry {
    pub fn plan(&self, hash: Id20, folder: &Path, picked: Option<&[usize]>) {
        let plan = Plan {
            folder: folder.to_owned(),
            picked: picked.map(|p| p.iter().copied().collect()),
        };
        lock(&self.plans).insert(hash, plan);
    }

    /// The open torrent's files, to pick or park one while it runs.
    pub fn files(&self, hash: &Id20) -> Option<Arc<Files>> {
        lock(&self.open).get(hash)?.upgrade()
    }

    pub fn forget(&self, hash: &Id20) {
        lock(&self.plans).remove(hash);
        lock(&self.open).remove(hash);
    }

    pub fn parts_path(folder: &Path, hash: &Id20) -> PathBuf {
        folder.join(format!(".{}.parts", hash.as_string()))
    }
}

enum Route {
    /// librqbit's own file.
    Inner,
    /// A file picked after the torrent opened, held here.
    Own(File),
    /// Not picked: the bytes live in the parts file.
    Parts,
}

/// The files of one open torrent.
pub struct Files {
    routes: RwLock<Vec<Route>>,
    picked: Option<HashSet<usize>>,
    parts: Mutex<Option<File>>,
    parts_path: PathBuf,
    offsets: Vec<u64>,
    lens: Vec<u64>,
    paths: Vec<PathBuf>,
}

impl Files {
    fn parts(&self) -> Result<MutexGuard<'_, Option<File>>> {
        let mut g = lock(&self.parts);
        if g.is_none() {
            *g = Some(
                OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(&self.parts_path)?,
            );
        }
        Ok(g)
    }

    fn parts_read(&self, at: u64, buf: &mut [u8]) -> Result<()> {
        let g = self.parts()?;
        let f = g.as_ref().expect("opened above");
        // Bytes never written read as zeros, so the piece check fails and it is fetched.
        let have = f.metadata()?.len().saturating_sub(at).min(buf.len() as u64) as usize;
        buf[have..].fill(0);
        if have > 0 {
            f.pread_exact(at, &mut buf[..have])?;
        }
        Ok(())
    }

    /// Moves a file that was not picked onto the disk, with any bytes it already has.
    pub fn pick(&self, i: usize) -> Result<()> {
        let mut routes = self.routes.write().unwrap_or_else(|e| e.into_inner());
        if !matches!(routes[i], Route::Parts) {
            return Ok(());
        }
        if let Some(dir) = self.paths[i].parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.paths[i])?;
        let mut buf = vec![0u8; 1 << 20];
        let mut done = 0;
        while done < self.lens[i] {
            let n = (self.lens[i] - done).min(buf.len() as u64) as usize;
            self.parts_read(self.offsets[i] + done, &mut buf[..n])?;
            if buf[..n].iter().any(|&b| b != 0) {
                file.pwrite_all(done, &buf[..n])?;
            }
            done += n as u64;
        }
        routes[i] = Route::Own(file);
        Ok(())
    }

    /// Takes a file off the disk. Only for files with no finished piece: its bytes are
    /// dropped, and any piece that needed them is fetched again.
    pub fn park(&self, i: usize) -> Result<()> {
        let mut routes = self.routes.write().unwrap_or_else(|e| e.into_inner());
        if matches!(routes[i], Route::Parts) {
            return Ok(());
        }
        routes[i] = Route::Parts; // drops an own handle before the delete
        match std::fs::remove_file(&self.paths[i]) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

#[derive(Clone)]
pub struct PartsFactory {
    fs: FilesystemStorageFactory,
    reg: Arc<Registry>,
}

impl PartsFactory {
    pub fn new(reg: Arc<Registry>) -> Self {
        PartsFactory {
            fs: FilesystemStorageFactory::default(),
            reg,
        }
    }
}

impl StorageFactory for PartsFactory {
    type Storage = PartsStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> Result<PartsStorage> {
        let inner: Box<dyn TorrentStorage> = Box::new(self.fs.create(shared, metadata)?);
        let hash = shared.info_hash;
        let plan = lock(&self.reg.plans).get(&hash).cloned();
        let folder = plan.as_ref().map(|p| p.folder.clone()).unwrap_or_default();
        let infos = &metadata.file_infos;
        let files = Arc::new(Files {
            routes: RwLock::new(infos.iter().map(|_| Route::Inner).collect()),
            // Unknown torrent: behave like plain librqbit.
            picked: plan.and_then(|p| p.picked),
            parts: Mutex::new(None),
            parts_path: Registry::parts_path(&folder, &hash),
            offsets: infos.iter().map(|f| f.offset_in_torrent).collect(),
            lens: infos.iter().map(|f| f.len).collect(),
            paths: infos
                .iter()
                .map(|f| folder.join(&f.relative_filename))
                .collect(),
        });
        lock(&self.reg.open).insert(hash, Arc::downgrade(&files));
        Ok(PartsStorage { inner, files })
    }

    fn is_type_id(&self, type_id: TypeId) -> bool {
        // Session persistence only accepts filesystem storage; this is one underneath.
        TypeId::of::<Self>() == type_id || self.fs.is_type_id(type_id)
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

pub struct PartsStorage {
    inner: Box<dyn TorrentStorage>,
    files: Arc<Files>,
}

impl PartsStorage {
    fn route<R>(&self, i: usize, f: impl FnOnce(&Route) -> R) -> R {
        f(&self.files.routes.read().unwrap_or_else(|e| e.into_inner())[i])
    }
}

impl TorrentStorage for PartsStorage {
    fn init(&mut self, shared: &ManagedTorrentShared, metadata: &TorrentMetadata) -> Result<()> {
        let existed: Vec<bool> = self.files.paths.iter().map(|p| p.exists()).collect();
        self.inner.init(shared, metadata)?;
        let Some(picked) = &self.files.picked else {
            return Ok(());
        };
        let mut routes = self.files.routes.write().unwrap_or_else(|e| e.into_inner());
        for (i, info) in metadata.file_infos.iter().enumerate() {
            // A file that was there before stays the user's file.
            if !picked.contains(&i) && !existed[i] && !info.attrs.padding {
                let _ = std::fs::remove_file(&self.files.paths[i]);
                routes[i] = Route::Parts;
            }
        }
        Ok(())
    }

    fn pread_exact(&self, i: usize, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.route(i, |r| match r {
            Route::Inner => self.inner.pread_exact(i, offset, buf),
            Route::Own(f) => f.pread_exact(offset, buf),
            Route::Parts => self.files.parts_read(self.files.offsets[i] + offset, buf),
        })
    }

    fn pwrite_all(&self, i: usize, offset: u64, buf: &[u8]) -> Result<()> {
        self.route(i, |r| match r {
            Route::Inner => self.inner.pwrite_all(i, offset, buf),
            Route::Own(f) => f.pwrite_all(offset, buf),
            Route::Parts => {
                let g = self.files.parts()?;
                g.as_ref()
                    .expect("opened")
                    .pwrite_all(self.files.offsets[i] + offset, buf)
            }
        })
    }

    fn pwrite_all_vectored(&self, i: usize, offset: u64, bufs: [IoSlice<'_>; 2]) -> Result<usize> {
        if self.route(i, |r| matches!(r, Route::Inner)) {
            return self.inner.pwrite_all_vectored(i, offset, bufs);
        }
        let mut at = offset;
        for b in bufs.iter() {
            self.pwrite_all(i, at, b)?;
            at += b.len() as u64;
        }
        Ok((at - offset) as usize)
    }

    fn remove_file(&self, i: usize, filename: &Path) -> Result<()> {
        self.route(i, |r| match r {
            Route::Inner => self.inner.remove_file(i, filename),
            Route::Own(_) => Ok(std::fs::remove_file(&self.files.paths[i])?),
            Route::Parts => Ok(()),
        })
    }

    fn remove_directory_if_empty(&self, path: &Path) -> Result<()> {
        self.inner.remove_directory_if_empty(path)
    }

    fn ensure_file_length(&self, i: usize, len: u64) -> Result<()> {
        self.route(i, |r| match r {
            Route::Inner => self.inner.ensure_file_length(i, len),
            Route::Own(f) => Ok(f.set_len(len)?),
            Route::Parts => Ok(()),
        })
    }

    fn take(&self) -> Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(PartsStorage {
            inner: self.inner.take()?,
            files: self.files.clone(),
        }))
    }

    fn on_piece_completed(&self, piece: ValidPieceIndex) -> Result<()> {
        self.inner.on_piece_completed(piece)
    }
}
