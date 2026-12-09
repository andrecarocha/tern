//! Snapshots of unsaved documents in a private folder, so a crash or a forced
//! quit doesn't lose them.
//!
//! Every snapshot write and removal for one document is ordered by that
//! document's floor: the highest version written or discarded. A write lands
//! only above the floor, so late, duplicate and reordered background writes
//! can never bring back text the user saved or chose not to keep.
//!
//! Each running Tern is a session. Every file it writes is named
//! `<session>.…`, and it holds an exclusive lock on `.<session>.lock` until it
//! exits or dies. Recovery takes only the files of sessions whose lock is
//! free, so a second Tern on the same folder never takes the first one's work.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use ropey::Rope;

use crate::Document;
use crate::document::DiskStamp;

const MAGIC: &[u8] = b"tern-recovery 2\n";
const SUFFIX: &str = ".tern-recovery";
const TEMP_SUFFIX: &str = ".tern-recovery.tmp";
const LOCK_SUFFIX: &str = ".lock";
const STAGED_LOCK_SUFFIX: &str = ".lock.new";

static NONCE: AtomicU64 = AtomicU64::new(0);
static SESSIONS: AtomicU64 = AtomicU64::new(0);

/// Every file it writes is `dir.join(<generated name>)`; the user's path is
/// only data inside a file.
pub struct RecoveryStore {
    session: Arc<Session>,
    next: AtomicU64,
}

impl RecoveryStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let id = session_id(
            nanos,
            std::process::id(),
            SESSIONS.fetch_add(1, Ordering::Relaxed),
        );
        Self {
            session: Arc::new(Session {
                dir: dir.into(),
                id,
                lock: Mutex::new(None),
                generation: AtomicU64::new(0),
                restored: AtomicU64::new(0),
                slots: Mutex::new(Vec::new()),
            }),
            next: AtomicU64::new(0),
        }
    }

    /// A slot with a fresh snapshot file, unique across processes and launches.
    pub fn slot(&self) -> RecoverySlot {
        RecoverySlot::new(self.session.clone(), self.next_id(), SlotState::default())
    }

    fn next_id(&self) -> String {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        format!("{}.{n:x}", self.session.id)
    }

    /// Every valid snapshot left by a Tern that is no longer running, as a
    /// dirty document, oldest first. Each is moved into this session and keeps
    /// its file through `slot`, so a second crash before the next edit still
    /// has it. A document is bound to its file only if the file is still as
    /// the document last opened or saved it and no newer snapshot binds to it,
    /// whether taken here or by a Tern launching at the same moment;
    /// otherwise it comes back as an unbound copy, so ⌘S asks for a path
    /// instead of writing the file. Invalid files are left on disk, since a
    /// newer Tern may own them. A snapshot that can't be read, locked or moved
    /// now, or whose Tern's lock file can't be opened, is left for a later
    /// launch and counted in `skipped`. If the listing fails partway, the
    /// files it didn't reach stay on disk and `incomplete` is set. Leftover
    /// temp files are deleted. Never opens the user's files.
    pub fn recover(&self) -> io::Result<RecoveryScan> {
        let entries = match fs::read_dir(&self.session.dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(RecoveryScan::default());
            }
            entries => entries?,
        };
        // Names that aren't UTF-8 aren't Tern's: it names its files in hex.
        self.recover_from(entries.filter_map(|entry| match entry {
            Ok(entry) => entry.file_name().into_string().ok().map(Ok),
            Err(err) => Some(Err(err)),
        }))
    }

    /// `recover` over `names`, the folder's entries in the order `read_dir`
    /// yields them. That listing is not a snapshot: other Terns create and
    /// rename files while it runs.
    fn recover_from(
        &self,
        names: impl IntoIterator<Item = io::Result<String>>,
    ) -> io::Result<RecoveryScan> {
        let dir = &self.session.dir;
        let mut live = HashMap::new();
        let mut found = Vec::new();
        let mut leftovers = Vec::new();
        let mut skipped = 0;
        let mut incomplete = false;
        for name in names {
            // std's `ReadDir` ends after an error, so the rest of the folder
            // goes unseen.
            let name = match name {
                Ok(name) => name,
                Err(err) => {
                    log::error!("couldn't list the whole recovery folder: {err}");
                    incomplete = true;
                    continue;
                }
            };
            // A staged lock exists before its session's `.lock` does, so it
            // says nothing about whether that session is running.
            if name.ends_with(STAGED_LOCK_SUFFIX) {
                continue;
            }
            let session = session_of(&name);
            if session == self.session.id {
                continue;
            }
            let path = dir.join(&name);
            match live
                .entry(session.to_owned())
                .or_insert_with(|| liveness(dir, session))
            {
                Liveness::Gone => {}
                Liveness::Running => continue,
                Liveness::Unknown => {
                    if !name.starts_with('.') && name.ends_with(SUFFIX) {
                        skipped += 1;
                    }
                    continue;
                }
            }
            if name.starts_with('.') {
                if name.ends_with(TEMP_SUFFIX) || name.ends_with(LOCK_SUFFIX) {
                    leftovers.push(path);
                }
                continue;
            }
            if !name.ends_with(SUFFIX) {
                continue;
            }
            let (modified, bytes) = match read_with_mtime(&path) {
                // Another Tern took it after the listing.
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    log::error!("couldn't read the recovery snapshot {name}: {err}");
                    skipped += 1;
                    continue;
                }
                Ok(read) => read,
            };
            let Some(snapshot) = decode(&bytes) else {
                continue;
            };
            found.push((modified, name, snapshot));
        }
        found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

        // Oldest first. `None` is one another Tern took first. It still counts
        // for binding, since that Tern may bind its file, but it opens there.
        let mut contenders = Vec::new();
        for (_, name, snapshot) in found {
            if let Err(err) = self.session.claim() {
                log::error!("couldn't lock the recovery folder to take {name}: {err}");
                skipped += 1;
                continue;
            }
            let id = self.next_id();
            // Read before the rename: if the folder is lost after it, the
            // snapshot then counts as written before that and is restored.
            let generation = self.session.generation.load(Ordering::Acquire);
            match fs::rename(dir.join(&name), snapshot_file(dir, &id)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    contenders.push((None, snapshot));
                }
                Err(err) => {
                    log::error!("couldn't take the recovery snapshot {name}: {err}");
                    skipped += 1;
                }
                Ok(()) => contenders.push((Some((id, generation)), snapshot)),
            }
        }

        // Newest first, so only the newest snapshot whose file is unchanged
        // binds to it, here or in the Tern that took it. One left on disk
        // can't be reopened now, so it takes no file.
        let mut bound = HashSet::new();
        let restores: Vec<Restore> = contenders
            .iter()
            .rev()
            .map(|(_, snapshot)| {
                let Some(path) = snapshot.path.as_deref() else {
                    return Ok(None);
                };
                if snapshot.binding.is_none() {
                    return Err(CopyReason::WasCopy);
                }
                match snapshot.unchanged_file(FileKey::of) {
                    Some((file, base)) if !bound.contains(&file) => {
                        bound.insert(file);
                        Ok(base)
                    }
                    Some(_) => Err(CopyReason::NewerSnapshot),
                    None if bound.contains(&FileKey::of(path)) => Err(CopyReason::NewerSnapshot),
                    None => Err(CopyReason::FileChanged),
                }
            })
            .collect();
        let recovered = contenders
            .into_iter()
            .zip(restores.into_iter().rev())
            .filter_map(|((taken, snapshot), restore)| {
                let (id, generation) = taken?;
                let copy = restore.err();
                let document = snapshot.into_document(restore);
                let body = Body::of(&document);
                let state = SlotState {
                    floor: body.version,
                    on_disk: Some((body, generation)),
                };
                Some(Recovered {
                    document,
                    slot: RecoverySlot::new(self.session.clone(), id, state),
                    copy,
                })
            })
            .collect();
        for leftover in leftovers {
            fs::remove_file(leftover).ok();
        }
        Ok(RecoveryScan {
            recovered,
            skipped,
            incomplete,
        })
    }
}

/// What `RecoveryStore::recover` found.
#[derive(Default)]
pub struct RecoveryScan {
    /// Every snapshot taken into this session, oldest first.
    pub recovered: Vec<Recovered>,
    /// How many snapshots couldn't be read or taken now, or belong to a Tern
    /// whose lock couldn't be opened. They stay on disk for the next launch.
    /// One another Tern took is not counted.
    pub skipped: usize,
    /// Whether listing the folder failed partway. The snapshots it didn't
    /// reach, if any, stay on disk for the next launch and aren't counted.
    pub incomplete: bool,
}

/// One running Tern's claim on the files named after it.
#[derive(Debug)]
struct Session {
    dir: PathBuf,
    id: String,
    /// The locked `.<id>.lock`, from the first file this session writes.
    lock: Mutex<Option<File>>,
    /// How many times this session found its lock file gone and locked
    /// again. That happens when the folder was deleted, and every snapshot
    /// written before it went with the folder.
    generation: AtomicU64,
    /// The generation for which every slot's snapshot was written again.
    restored: AtomicU64,
    /// Every slot of this session, so their snapshots can be written again.
    slots: Mutex<Vec<Weak<SlotInner>>>,
}

impl Session {
    /// Hold the lock on `.<id>.lock` before writing anything, so another Tern
    /// never sees this session's files without a held lock. If that file is
    /// missing or is not the one this session holds, the folder was deleted,
    /// and maybe made again by another Tern: lock again. The old lock is
    /// released only once the new one is in place.
    fn claim(&self) -> io::Result<()> {
        let mut lock = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let lost = match &*lock {
            None => false,
            Some(held) if held_at(held, &lock_file(&self.dir, &self.id))? => return Ok(()),
            Some(_) => true,
        };
        *lock = Some(self.new_lock()?);
        if lost {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    /// If this session has written and its folder was deleted since, make
    /// the folder again, lock again, and write every snapshot again. A
    /// session that never wrote has nothing to lose and makes no folder.
    fn recheck(self: &Arc<Self>) -> io::Result<()> {
        let wrote = self
            .lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if wrote {
            self.claim()?;
        }
        self.restore()
    }

    /// Write every snapshot again that was written before the folder was last
    /// found deleted, so a window not edited since still has one. Idempotent.
    fn restore(self: &Arc<Self>) -> io::Result<()> {
        let generation = self.generation.load(Ordering::Acquire);
        if self.restored.load(Ordering::Acquire) >= generation {
            return Ok(());
        }
        let slots: Vec<Arc<SlotInner>> = {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            slots.retain(|slot| slot.strong_count() > 0);
            slots.iter().filter_map(Weak::upgrade).collect()
        };
        let mut result = Ok(());
        for inner in slots {
            let slot = RecoverySlot {
                session: self.clone(),
                inner,
            };
            result = result.and(slot.rewrite(generation));
        }
        if result.is_ok() {
            self.restored.fetch_max(generation, Ordering::AcqRel);
        }
        result
    }

    /// A new locked `.<id>.lock`, in a folder made if missing. It is locked
    /// under a staging name and then renamed, so it is never visible unlocked.
    fn new_lock(&self) -> io::Result<File> {
        create_private_dir(&self.dir)?;
        let staged = self.dir.join(format!(".{}{STAGED_LOCK_SUFFIX}", self.id));
        let file = private_file()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&staged)?;
        if !try_lock(&file, Lock::Exclusive)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another process holds this recovery session",
            ));
        }
        fs::rename(&staged, lock_file(&self.dir, &self.id))?;
        Ok(file)
    }
}

#[cfg(test)]
impl Drop for Session {
    fn drop(&mut self) {
        let _closing = crate::SPAWNING
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        self.lock
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

/// The session a folder entry belongs to: its name without a leading dot, up
/// to the first `.`.
fn session_of(name: &str) -> &str {
    let name = name.strip_prefix('.').unwrap_or(name);
    name.split_once('.').map_or(name, |(session, _)| session)
}

fn snapshot_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}{SUFFIX}"))
}

fn lock_file(dir: &Path, session: &str) -> PathBuf {
    dir.join(format!(".{session}{LOCK_SUFFIX}"))
}

/// Whether `path` is the file `held` has open.
#[cfg(unix)]
fn held_at(held: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let held = held.metadata()?;
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.dev() == held.dev() && meta.ino() == held.ino()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
fn held_at(_: &File, path: &Path) -> io::Result<bool> {
    path.try_exists()
}

/// The bytes of `path` and its modification time, from one open file, so
/// they describe the same file even if another Tern renames it meanwhile.
fn read_with_mtime(path: &Path) -> io::Result<(SystemTime, Vec<u8>)> {
    let mut file = File::open(path)?;
    let modified = file.metadata()?.modified()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok((modified, bytes))
}

/// Whether the Tern that owns a session may still be running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Liveness {
    Gone,
    Running,
    /// Its lock file exists but can't be opened. A running Tern's normally
    /// can, so its snapshots are counted as skipped rather than silently
    /// kept.
    Unknown,
}

/// A session without a lock file is gone, since a session locks before it
/// writes.
fn liveness(dir: &Path, session: &str) -> Liveness {
    // Readable: on NFS, Linux emulates `flock` with `fcntl` locks, and a
    // shared one needs a descriptor open for reading.
    match File::open(lock_file(dir, session)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Liveness::Gone,
        Err(err) => {
            log::error!("couldn't check the recovery session {session}: {err}");
            Liveness::Unknown
        }
        Ok(file) => {
            let lock = try_lock(&file, Lock::Shared);
            if let Err(err) = &lock {
                log::warn!("couldn't probe the recovery session {session}: {err}");
            }
            probed(lock)
        }
    }
}

/// What a shared lock on a session's lock file says. Shared, so two launches
/// probing one dead session at once don't take each other's probe for the
/// running Tern. An error counts as running and isn't counted as skipped:
/// `ENOLCK` on a local disk can hit a running Tern's lock for a moment.
fn probed(lock: io::Result<bool>) -> Liveness {
    match lock {
        Ok(true) => Liveness::Gone,
        Ok(false) | Err(_) => Liveness::Running,
    }
}

#[derive(Clone, Copy)]
enum Lock {
    Shared,
    Exclusive,
}

/// Take `lock` on `file` without waiting; `Ok(false)` if another open file
/// holds a lock that conflicts with it. The lock is released when the file is
/// closed, which the kernel also does when the process dies.
#[cfg(unix)]
fn try_lock(file: &File, lock: Lock) -> io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    let operation = match lock {
        Lock::Shared => libc::LOCK_SH,
        Lock::Exclusive => libc::LOCK_EX,
    };
    // SAFETY: `flock` only uses the descriptor, which `file` keeps open.
    if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    lock_failed(io::Error::last_os_error(), || on_local_disk(file))
}

/// What a failed `flock` means: `Ok(false)` if another open file holds the
/// lock. A file system that can't lock (some network mounts) gives
/// `Ok(true)`: as without `flock`, every Tern then assumes it is the only one.
/// `ENOLCK` means that only on a network mount. On a local disk it means the
/// kernel is out of lock records for now, so it is an error and the next
/// write tries again.
#[cfg(unix)]
fn lock_failed(err: io::Error, on_local_disk: impl FnOnce() -> bool) -> io::Result<bool> {
    const NO_LOCKS: [i32; 3] = [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EBADF];
    match err.raw_os_error() {
        _ if err.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Some(code) if NO_LOCKS.contains(&code) => Ok(true),
        Some(libc::ENOLCK) if !on_local_disk() => Ok(true),
        _ => Err(err),
    }
}

/// Whether `file` is on a local disk rather than a network mount. If that
/// can't be told, it counts as local.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn on_local_disk(file: &File) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `fstatfs` writes only into `stat` and only reads the
    // descriptor, which `file` keeps open.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return true;
    }
    // SAFETY: `fstatfs` succeeded, so it filled `stat`.
    let stat = unsafe { stat.assume_init() };
    #[cfg(target_os = "macos")]
    return stat.f_flags & libc::MNT_LOCAL as u32 != 0;
    // Linux has no local flag, so this names the network file systems:
    // NFS, SMB, CIFS and SMB2.
    #[cfg(target_os = "linux")]
    return !matches!(
        stat.f_type as u32,
        0x6969 | 0x517B | 0xFF53_4D42 | 0xFE53_4D42
    );
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn on_local_disk(_: &File) -> bool {
    true
}

/// Without `flock`, every Tern assumes it is the only one.
#[cfg(not(unix))]
fn try_lock(_: &File, _: Lock) -> io::Result<bool> {
    Ok(true)
}

/// The clock tells apart launches that reuse a process id, which macOS
/// recycles. The process id and the per-process count break ties, since the
/// clock alone repeats (macOS gives microseconds).
fn session_id(nanos: u128, pid: u32, count: u64) -> String {
    format!("{nanos:x}-{pid:x}-{count:x}")
}

/// What every spelling of one file has in common, for telling whether two
/// paths name the same file. It is not a path to open or show.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileKey(Key);

/// A found file's key and a missing file's key never match, since only the
/// missing one's name is folded.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    /// `canonicalize()`. On APFS and HFS+ every spelling of one file gives
    /// one path, but on exFAT it can keep the spelling it was given.
    Found(PathBuf),
    /// The folder resolved and the name folded the way the volume compares
    /// names, since a recovered window can be bound to a file that was
    /// deleted and the system can't say how it was spelled.
    Missing(PathBuf),
}

impl FileKey {
    pub fn of(path: &Path) -> Self {
        if let Ok(found) = path.canonicalize() {
            return Self(Key::Found(found));
        }
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let missing = match (path.parent().map(Path::canonicalize), path.file_name()) {
            (Some(Ok(folder)), Some(name)) => {
                let folded = name.to_str().and_then(|name| fold_name(&folder, name));
                folder.join(folded.as_deref().map_or(name, std::ffi::OsStr::new))
            }
            _ => path,
        };
        Self(Key::Missing(missing))
    }

    fn is_found(&self) -> bool {
        matches!(self.0, Key::Found(_))
    }
}

/// What a volume ignores when it compares two names.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ignores {
    Normalization,
    CaseAndNormalization,
    /// Case-insensitive HFS+ also skips 16 invisible format characters.
    HfsCaseAndNormalization,
}

/// `name` in `folder` folded the way the volume compares names, or `None`
/// when the volume compares names as spelled or can't be asked.
#[cfg(target_os = "macos")]
fn fold_name(folder: &Path, name: &str) -> Option<String> {
    fold(name, ignores(folder)?)
}

/// Volumes that ignore case are asked through `pathconf`. APFS and HFS+
/// ignore normalization even when they tell case apart.
#[cfg(target_os = "macos")]
fn ignores(folder: &Path) -> Option<Ignores> {
    use std::os::unix::ffi::OsStrExt as _;

    let folder = std::ffi::CString::new(folder.as_os_str().as_bytes()).ok()?;
    let kind = fs_type(&folder);
    // SAFETY: `folder` is NUL-terminated and outlives the call.
    let ignores_case = unsafe { libc::pathconf(folder.as_ptr(), libc::_PC_CASE_SENSITIVE) } == 0;
    match (ignores_case, kind.as_deref()) {
        (true, Some(b"hfs")) => Some(Ignores::HfsCaseAndNormalization),
        (true, _) => Some(Ignores::CaseAndNormalization),
        (false, Some(b"apfs" | b"hfs")) => Some(Ignores::Normalization),
        (false, _) => None,
    }
}

/// The type of the volume holding `folder`, such as `apfs` or `hfs`.
#[cfg(target_os = "macos")]
fn fs_type(folder: &std::ffi::CStr) -> Option<Vec<u8>> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `statfs` writes only into `stat` and reads the NUL-terminated
    // `folder`, which outlives the call.
    if unsafe { libc::statfs(folder.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `statfs` succeeded, so it filled `stat`, and the kernel ends
    // `f_fstypename` with a NUL.
    let kind = unsafe { std::ffi::CStr::from_ptr(stat.assume_init_ref().f_fstypename.as_ptr()) };
    Some(kind.to_bytes().to_vec())
}

#[cfg(target_os = "macos")]
fn fold(name: &str, ignores: Ignores) -> Option<String> {
    use core_foundation::base::TCFType as _;
    use core_foundation::string::CFString;
    use core_foundation_sys::base::kCFAllocatorDefault;
    use core_foundation_sys::string::{
        CFStringCreateMutableCopy, CFStringFold, CFStringNormalize, kCFCompareCaseInsensitive,
        kCFStringNormalizationFormD,
    };

    let skipped: String;
    let name = if ignores == Ignores::HfsCaseAndNormalization {
        skipped = name.chars().filter(|c| !hfs_skips(*c)).collect();
        &skipped
    } else {
        name
    };
    let name = CFString::new(name);
    // SAFETY: `name` is a valid CFString for the copy. The copy is a new
    // mutable string that only this block touches, and `wrap_under_create_rule`
    // takes over its one reference.
    unsafe {
        let folded = CFStringCreateMutableCopy(kCFAllocatorDefault, 0, name.as_concrete_TypeRef());
        if folded.is_null() {
            return None;
        }
        CFStringNormalize(folded, kCFStringNormalizationFormD);
        if ignores != Ignores::Normalization {
            // Folding can leave a decomposed string out of order, so
            // normalize again after it.
            CFStringFold(folded, kCFCompareCaseInsensitive, std::ptr::null());
            CFStringNormalize(folded, kCFStringNormalizationFormD);
        }
        Some(CFString::wrap_under_create_rule(folded).to_string())
    }
}

/// The characters case-insensitive HFS+ leaves out when it compares names,
/// measured on an HFS+ disk image over every code point.
#[cfg(target_os = "macos")]
fn hfs_skips(c: char) -> bool {
    matches!(
        c,
        '\u{200C}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{206A}'..='\u{206F}' | '\u{FEFF}'
    )
}

/// Elsewhere names compare as spelled, as Linux file systems do.
#[cfg(not(target_os = "macos"))]
fn fold_name(_: &Path, _: &str) -> Option<String> {
    None
}

/// Create `dir` and any missing parent, readable only by the user.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Options for a new file readable only by the user.
fn private_file() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// One document's snapshot file plus the floor that orders every write and
/// removal for it.
#[derive(Clone, Debug)]
pub struct RecoverySlot {
    session: Arc<Session>,
    inner: Arc<SlotInner>,
}

#[derive(Debug)]
struct SlotInner {
    id: String,
    state: Mutex<SlotState>,
}

#[derive(Debug, Default)]
struct SlotState {
    /// The highest version written or discarded.
    floor: u64,
    /// What the snapshot file holds, at version `floor`, and the session
    /// generation it was written in.
    on_disk: Option<(Body, u64)>,
}

impl RecoverySlot {
    fn new(session: Arc<Session>, id: String, state: SlotState) -> Self {
        let inner = Arc::new(SlotInner {
            id,
            state: Mutex::new(state),
        });
        let mut slots = session.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.retain(|slot| slot.strong_count() > 0);
        slots.push(Arc::downgrade(&inner));
        drop(slots);
        Self { session, inner }
    }

    fn file(&self) -> PathBuf {
        snapshot_file(&self.session.dir, &self.inner.id)
    }

    /// The state changes only through plain assignments, so a panic elsewhere
    /// while it was locked cannot leave it half changed.
    fn state(&self) -> MutexGuard<'_, SlotState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The document's unsaved state, or `None` when it is clean. O(1), with no
    /// I/O and no lock, so it is safe on the main thread.
    pub fn capture(&self, document: &Document) -> Option<Draft> {
        document.is_dirty().then(|| Draft {
            slot: self.clone(),
            body: Body::of(document),
        })
    }

    /// Changes up to `through_version` need no recovery. Removes the snapshot
    /// unless a newer one is already committed, and rejects every later write
    /// at or below that version. Idempotent.
    pub fn discard(&self, through_version: u64) -> io::Result<()> {
        let mut state = self.state();
        if state.floor > through_version {
            return Ok(());
        }
        state.floor = through_version;
        state.on_disk = None;
        match fs::remove_file(self.file()) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    }

    /// Write a complete, synced temp file of `body` next to the snapshot.
    /// Holds no slot lock, so the main thread never waits on this fsync.
    fn stage(&self, body: &Body) -> io::Result<PathBuf> {
        let session = &self.session;
        session.claim()?;
        let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
        let name = format!(".{}.{nonce:x}{TEMP_SUFFIX}", self.inner.id);
        let temp = session.dir.join(name);
        let mut written = body.encode_to(&temp);
        if written
            .as_ref()
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            // The folder was deleted, and this session's lock with it.
            written = session.claim().and_then(|()| body.encode_to(&temp));
        }
        if written.is_err() {
            fs::remove_file(&temp).ok();
        }
        written.map(|()| temp)
    }

    /// Rename `temp` into place if `body` is newer than the floor or, with
    /// `lost_in`, if `body` is still the snapshot and was written before the
    /// folder was lost in that generation. Runs under the same lock `discard`
    /// holds while it unlinks, so the two can never interleave.
    fn commit(&self, body: Body, temp: PathBuf, lost_in: Option<u64>) -> io::Result<bool> {
        let mut state = self.state();
        let current = match lost_in {
            None => body.version > state.floor,
            Some(generation) => state.on_disk.as_ref().is_some_and(|(on_disk, written_in)| {
                on_disk.version == body.version && *written_in < generation
            }),
        };
        let committed = if current {
            // Read before the rename: if the folder is lost after it, the
            // snapshot then counts as written before that and is restored.
            let generation = self.session.generation.load(Ordering::Acquire);
            fs::rename(&temp, self.file()).map(|()| {
                state.floor = body.version;
                state.on_disk = Some((body, generation));
                true
            })
        } else {
            Ok(false)
        };
        drop(state);
        if !matches!(committed, Ok(true)) {
            fs::remove_file(&temp).ok();
        }
        committed
    }

    /// Write the snapshot again if it was written before the folder was lost
    /// in `generation`.
    fn rewrite(&self, generation: u64) -> io::Result<()> {
        let body = match &self.state().on_disk {
            Some((body, written_in)) if *written_in < generation => body.clone(),
            _ => return Ok(()),
        };
        let temp = self.stage(&body)?;
        self.commit(body, temp, Some(generation)).map(drop)
    }
}

/// A document's text at one version, writable from any thread.
pub struct Draft {
    slot: RecoverySlot,
    body: Body,
}

impl Draft {
    /// Make this draft the snapshot on disk, atomically, and return whether it
    /// wrote one. Writes nothing when a write or discard at or above its
    /// version already happened. A draft with no file to save to and no text
    /// has nothing to recover, so it removes the snapshot instead. Either way,
    /// if the folder was deleted since this session's last write, every
    /// window's snapshot is written again, so a quit with nothing edited since
    /// still leaves them. Blocking I/O, including an fsync per snapshot.
    pub fn write(self) -> io::Result<bool> {
        let session = self.slot.session.clone();
        let wrote = if self.body.version <= self.slot.state().floor {
            Ok(false)
        } else if !self.body.bound && self.body.text.len_bytes() == 0 {
            self.slot.discard(self.body.version).map(|()| false)
        } else {
            self.stage().and_then(|temp| self.commit(temp))
        };
        let restored = session.recheck();
        let wrote = wrote?;
        restored.map(|()| wrote)
    }

    fn stage(&self) -> io::Result<PathBuf> {
        self.slot.stage(&self.body)
    }

    fn commit(self, temp: PathBuf) -> io::Result<bool> {
        self.slot.commit(self.body, temp, None)
    }
}

/// A document's unsaved state at one version.
#[derive(Clone, Debug)]
struct Body {
    version: u64,
    /// The document's file, or for a recovered copy the file it came from.
    path: Option<PathBuf>,
    /// Whether saving writes `path`.
    bound: bool,
    /// The file as the document last read or wrote it.
    base: Option<DiskStamp>,
    text: Rope,
}

impl Body {
    fn of(document: &Document) -> Self {
        Self {
            version: document.version(),
            path: document
                .path()
                .or(document.recovered_from())
                .map(Path::to_path_buf),
            bound: document.path().is_some(),
            base: document.disk(),
            text: document.buffer().rope().clone(),
        }
    }

    fn encode_to(&self, temp: &Path) -> io::Result<()> {
        // A path that can't be stored exactly is dropped, never bound wrong.
        let path = self
            .path
            .as_deref()
            .and_then(|path| std::path::absolute(path).ok())
            .filter(|path| path.to_str().is_some());
        let binding = match &path {
            Some(path) if self.bound => Binding::of(path, self.base).and_then(Binding::encode),
            _ => None,
        };
        let binding = binding.as_deref().unwrap_or("-");
        let path = path.as_deref().and_then(Path::to_str).unwrap_or_default();
        let mut file = io::BufWriter::new(private_file().write(true).create_new(true).open(temp)?);
        file.write_all(MAGIC)?;
        writeln!(file, "{} {} {binding}", path.len(), self.text.len_bytes())?;
        file.write_all(path.as_bytes())?;
        for chunk in self.text.chunks() {
            file.write_all(chunk.as_bytes())?;
        }
        file.into_inner()?.sync_all()
    }
}

/// How a snapshot binds its document to the file again at launch. It comes
/// from the document's base, the stamp it took when it last opened or saved
/// the file, never from the file as the snapshot found it: a change another
/// app made before the crash would then pass for the document's own file, and
/// the first save after recovery would overwrite it without asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binding {
    /// Bind if the file is still the one the document last read or wrote.
    File(DiskStamp),
    /// The file was gone when the snapshot was taken. Bind if it still is,
    /// since a save then writes it again, as it would have before the crash.
    /// The base goes with it, so a file that appears later is a change.
    Missing(Option<DiskStamp>),
}

impl Binding {
    /// `None` when the file can't be checked or the document has no base:
    /// the snapshot then never binds. Only the file's existence is read here.
    /// A file that is gone holds nothing a save could overwrite, which is why
    /// a save before the crash would have written it without asking too.
    fn of(path: &Path, base: Option<DiskStamp>) -> Option<Self> {
        match fs::metadata(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Some(Self::Missing(base)),
            Err(_) => None,
            Ok(_) => base.map(Self::File),
        }
    }

    fn encode(self) -> Option<String> {
        match self {
            Self::File(base) => base.encode(),
            Self::Missing(base) => Some(match base.and_then(|base| base.encode()) {
                Some(base) => format!("missing:{base}"),
                None => "missing".to_owned(),
            }),
        }
    }

    fn decode(field: &str) -> Option<Self> {
        match field.strip_prefix("missing") {
            Some("") => Some(Self::Missing(None)),
            Some(base) => Some(Self::Missing(Some(DiskStamp::decode(
                base.strip_prefix(':')?,
            )?))),
            None => DiskStamp::decode(field).map(Self::File),
        }
    }
}

/// `Ok` binds the recovered document to its file, with the base a save
/// checks the file against; `Err` restores it as an unbound copy.
type Restore = Result<Option<DiskStamp>, CopyReason>;

/// A snapshot found at launch: a dirty document and the slot that owns its file.
pub struct Recovered {
    pub document: Document,
    pub slot: RecoverySlot,
    /// Why `document` is an unbound copy of the file it came from, if it is.
    pub copy: Option<CopyReason>,
}

/// Why a recovered document came back as an unbound "(recovered)" copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyReason {
    /// The file isn't as the snapshot left it: it changed since the document
    /// last opened or saved it, it was deleted after the snapshot or appeared
    /// after one that found it gone, or it couldn't be checked at launch. A
    /// file already gone at the snapshot and still gone at launch binds.
    FileChanged,
    /// A newer recovered snapshot whose file is unchanged is bound to it.
    NewerSnapshot,
    /// The snapshot was never bound to the file: the window already held a
    /// "(recovered)" copy, or the file couldn't be checked when it was taken.
    WasCopy,
}

/// The contents of one snapshot file.
struct Snapshot {
    path: Option<PathBuf>,
    /// `None`: never bind to `path` (Untitled, a recovered copy, or a file
    /// that couldn't be checked or had no base).
    binding: Option<Binding>,
    text: String,
}

impl Snapshot {
    /// The file's key and the recovered document's base, if this snapshot
    /// may bind to the file and the file is still as its binding says.
    /// `key_of` is `FileKey::of`, or in a test one that changes the file first.
    fn unchanged_file(
        &self,
        key_of: impl FnOnce(&Path) -> FileKey,
    ) -> Option<(FileKey, Option<DiskStamp>)> {
        let path = self.path.as_deref()?;
        let now = match DiskStamp::read(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return None,
            Ok(now) => Some(now),
        };
        let base = match (self.binding?, now) {
            (Binding::File(base), Some(now)) if base.unchanged_since_restart(&now) => Some(now),
            (Binding::Missing(base), None) => base,
            _ => return None,
        };
        // A found file and a missing one get different keys. A file created
        // or deleted since the check would let another snapshot bind it too.
        let key = key_of(path);
        (key.is_found() == now.is_some()).then_some((key, base))
    }

    fn into_document(self, restore: Restore) -> Document {
        match restore {
            Ok(base) => Document::recovered(self.path, None, base, &self.text),
            Err(_) => Document::recovered(None, self.path, None, &self.text),
        }
    }
}

/// `MAGIC`, then "<path_len> <text_len> <binding>\n", then the path (empty for
/// Untitled) and the text. The lengths are decimal byte counts, and the
/// binding is `-` (never bind), the document's base stamp, or `missing`
/// optionally followed by ":<base stamp>". A stamp is "<mtime_ns>:<len>:<dev>:<ino>". Length
/// prefixes need no escaping, since macOS file names can hold newlines, and
/// the exact total length rejects a torn or padded file.
fn decode(bytes: &[u8]) -> Option<Snapshot> {
    let rest = bytes.strip_prefix(MAGIC)?;
    let newline = rest.iter().position(|&byte| byte == b'\n')?;
    let mut header = std::str::from_utf8(&rest[..newline]).ok()?.split(' ');
    let path_len: usize = header.next()?.parse().ok()?;
    let text_len: usize = header.next()?.parse().ok()?;
    let binding = match header.next()? {
        "-" => None,
        binding => Some(Binding::decode(binding)?),
    };
    if header.next().is_some() {
        return None;
    }
    let body = &rest[newline + 1..];
    if body.len() != path_len.checked_add(text_len)? {
        return None;
    }
    let (path, text) = body.split_at(path_len);
    let path = match std::str::from_utf8(path).ok()? {
        "" => None,
        path if Path::new(path).is_absolute() => Some(PathBuf::from(path)),
        _ => return None,
    };
    Some(Snapshot {
        path,
        binding,
        text: std::str::from_utf8(text).ok()?.to_owned(),
    })
}

/// The text of every snapshot in `dir`, whichever Tern owns it, sorted,
/// without taking any: what the folder would give back if every Tern died now.
#[cfg(any(test, feature = "test-support"))]
pub fn snapshot_texts(dir: &Path) -> Vec<String> {
    let mut texts: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.ends_with(SUFFIX) && !name.starts_with('.')
        })
        .filter_map(|entry| decode(&fs::read(entry.path()).ok()?))
        .map(|snapshot| snapshot.text)
        .collect();
    texts.sort();
    texts
}

#[cfg(test)]
mod tests {
    use crate::SaveError;
    use std::sync::Barrier;

    use super::*;

    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tern-recovery-{test}-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        dir
    }

    fn edited(text: &str) -> Document {
        let mut document = Document::new();
        document.insert(text);
        document
    }

    fn restorable(dir: &Path) -> Vec<(Option<PathBuf>, String)> {
        RecoveryStore::new(dir)
            .recover()
            .unwrap()
            .recovered
            .into_iter()
            .map(|Recovered { document, .. }| {
                assert!(document.is_dirty(), "a recovered document is unsaved");
                (document.path().map(Path::to_path_buf), document.text())
            })
            .collect()
    }

    fn texts(dir: &Path) -> Vec<String> {
        restorable(dir).into_iter().map(|(_, text)| text).collect()
    }

    /// The folder's entries, leaving out session locks.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .filter(|name| !name.ends_with(LOCK_SUFFIX))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn path_bound_and_untitled_documents_round_trip_as_dirty_documents() {
        let dir = folder("round-trip");
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let file = docs.join("my notes\nfinal café.md");
        fs::write(&file, "on disk").unwrap();
        let mut bound = Document::open(&file).unwrap();
        bound.insert("Edited\r\n👍🏽 ");
        let untitled = edited("scratch");

        let store = RecoveryStore::new(dir.join("recovery"));
        for document in [&bound, &untitled] {
            assert!(store.slot().capture(document).unwrap().write().unwrap());
        }
        drop(store);

        let mut found = restorable(&dir.join("recovery"));
        found.sort();
        assert_eq!(
            found,
            [
                (None, "scratch".to_owned()),
                (Some(file.clone()), "Edited\r\n👍🏽 on disk".to_owned()),
            ]
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "on disk");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn multi_chunk_text_round_trips() {
        let dir = folder("multi-chunk");
        let text = "# Ünïcode heading\n\nSome prose, then 👍🏽.\n".repeat(2_000);
        assert!(text.len() > 64 * 1024);
        let document = edited(&text);
        let store = RecoveryStore::new(&dir);
        assert!(store.slot().capture(&document).unwrap().write().unwrap());
        drop(store);
        assert_eq!(texts(&dir), [text]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn recovers_oldest_first() {
        let dir = folder("oldest-first");
        let store = RecoveryStore::new(&dir);
        for text in ["older", "newer"] {
            assert!(
                store
                    .slot()
                    .capture(&edited(text))
                    .unwrap()
                    .write()
                    .unwrap()
            );
        }
        drop(store);
        let now = SystemTime::now();
        for name in names(&dir) {
            let file = fs::File::options()
                .write(true)
                .open(dir.join(&name))
                .unwrap();
            let snapshot = fs::read_to_string(dir.join(&name)).unwrap();
            let age = if snapshot.ends_with("older") { 60 } else { 30 };
            file.set_modified(now - std::time::Duration::from_secs(age))
                .unwrap();
        }
        assert_eq!(texts(&dir), ["older", "newer"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn clean_document_captures_nothing() {
        let dir = folder("clean");
        let slot = RecoveryStore::new(&dir).slot();
        assert!(slot.capture(&Document::from_text("as opened")).is_none());

        let file = std::env::temp_dir().join(format!("tern-clean-{}.md", std::process::id()));
        let mut document = edited("saved");
        document.save_as(&file).unwrap();
        assert!(slot.capture(&document).is_none());
        fs::remove_file(file).ok();
    }

    #[test]
    fn missing_folder_recovers_nothing() {
        let dir = folder("missing");
        assert!(
            RecoveryStore::new(&dir)
                .recover()
                .unwrap()
                .recovered
                .is_empty()
        );
        assert!(!dir.exists(), "recover creates nothing");
    }

    #[test]
    fn discard_removes_the_snapshot_and_a_missing_one_is_fine() {
        let dir = folder("discard");
        let slot = RecoveryStore::new(&dir).slot();
        let document = edited("draft");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["draft"]);

        slot.discard(document.version()).unwrap();
        assert!(snapshot_texts(&dir).is_empty());
        slot.discard(document.version()).unwrap();
        RecoveryStore::new(&dir).slot().discard(7).unwrap();
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn discard_of_an_older_version_keeps_a_newer_snapshot() {
        let dir = folder("discard-older");
        let slot = RecoveryStore::new(&dir).slot();
        let mut document = edited("a");
        let asked = document.version();
        document.insert("b");
        assert!(slot.capture(&document).unwrap().write().unwrap());

        slot.discard(asked).unwrap();
        assert_eq!(snapshot_texts(&dir), ["ab"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_draft_at_or_below_a_discarded_version_writes_nothing() {
        let dir = folder("discard-wins");
        let slot = RecoveryStore::new(&dir).slot();
        let mut document = edited("a");

        let late = slot.capture(&document).unwrap();
        slot.discard(document.version()).unwrap();
        assert!(
            !late.write().unwrap(),
            "discard, then a write taken before it"
        );
        assert!(snapshot_texts(&dir).is_empty());

        let written = slot.capture(&document).unwrap();
        let duplicate = slot.capture(&document).unwrap();
        assert!(!written.write().unwrap(), "same version as the discard");
        assert!(!duplicate.write().unwrap());
        assert!(snapshot_texts(&dir).is_empty());

        document.insert("b");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        slot.discard(document.version()).unwrap();
        assert!(
            snapshot_texts(&dir).is_empty(),
            "write, then a discard at its version"
        );

        document.insert("c");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(
            snapshot_texts(&dir),
            ["abc"],
            "a newer edit is written again"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_older_draft_finishing_last_does_not_replace_a_newer_one() {
        let dir = folder("older-last");
        let slot = RecoveryStore::new(&dir).slot();
        let mut document = edited("a");
        let older = slot.capture(&document).unwrap();
        document.insert("b");
        let newer = slot.capture(&document).unwrap();

        assert!(newer.write().unwrap());
        assert!(!older.write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["ab"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_discard_between_staging_and_committing_wins() {
        let dir = folder("discard-mid-write");
        let slot = RecoveryStore::new(&dir).slot();
        let document = edited("draft");
        let draft = slot.capture(&document).unwrap();

        let temp = draft.stage().unwrap();
        assert_eq!(names(&dir).len(), 1, "the staged temp");
        slot.discard(document.version()).unwrap();
        assert!(!draft.commit(temp).unwrap());
        assert!(names(&dir).is_empty(), "no snapshot and no temp left");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn concurrent_drafts_converge_on_the_newest_version() {
        let dir = folder("concurrent");
        let store = RecoveryStore::new(&dir);
        for round in 0..5 {
            let slot = store.slot();
            let mut document = Document::new();
            let mut drafts: Vec<Option<Draft>> = (0..8)
                .map(|ix| {
                    document.insert(&format!("{round}:{ix} "));
                    slot.capture(&document)
                })
                .collect();
            let shuffled = [5, 2, 7, 0, 6, 3, 1, 4].map(|ix| drafts[ix].take().unwrap());
            let start = Barrier::new(shuffled.len());
            std::thread::scope(|scope| {
                for draft in shuffled {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        draft.write().unwrap();
                    });
                }
            });
            assert_eq!(snapshot_texts(&dir), [document.text()], "round {round}");
            slot.discard(document.version()).unwrap();
            assert!(names(&dir).is_empty(), "round {round}: no temp left");
        }
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn malformed_snapshots_are_ignored_and_kept_and_temps_are_swept() {
        let dir = folder("malformed");
        let store = RecoveryStore::new(&dir);
        assert!(
            store
                .slot()
                .capture(&edited("valid"))
                .unwrap()
                .write()
                .unwrap()
        );
        let valid = fs::read(dir.join(&names(&dir)[0])).unwrap();

        let mut padded = valid.clone();
        padded.push(b'x');
        let mut bad_magic = valid.clone();
        bad_magic[14] = b'3';
        let bad: [(&str, Vec<u8>); 12] = [
            ("truncated", valid[..valid.len() - 1].to_vec()),
            ("padded", padded),
            ("bad-magic", bad_magic),
            ("bad-counts", [MAGIC, b"0 x -\nabc"].concat()),
            ("not-utf8", [MAGIC, b"0 3 -\nca\xe9"].concat()),
            ("relative", [MAGIC, b"8 4 -\nnotes.mdtext"].concat()),
            ("extra-field", [MAGIC, b"0 1 - x\nv"].concat()),
            ("bad-binding", [MAGIC, b"0 1 bound\nv"].concat()),
            ("long-stamp", [MAGIC, b"0 1 1:2:3:4:5\nv"].concat()),
            (
                "missing-no-colon",
                [MAGIC, b"0 1 missing1:2:3:4\nv"].concat(),
            ),
            // Version 1 bound a snapshot to the file as it was at snapshot time.
            ("version-1", b"tern-recovery 1\n0 2 -\nv1".to_vec()),
            (
                "version-1-missing",
                b"tern-recovery 1\n12 2 missing\n/tmp/gone.mdv1".to_vec(),
            ),
        ];
        for (name, bytes) in &bad {
            fs::write(dir.join(format!("{name}{SUFFIX}")), bytes).unwrap();
        }
        for (name, bytes) in &bad[10..] {
            let current = [MAGIC, &bytes[MAGIC.len()..]].concat();
            assert!(
                decode(&current).is_some(),
                "{name} is valid but for its version"
            );
        }
        let temp = format!(".old.1-2{TEMP_SUFFIX}");
        fs::write(dir.join(&temp), &valid).unwrap();
        fs::write(dir.join("notes.txt"), &valid).unwrap();
        fs::write(dir.join("valid-text"), &valid).unwrap();
        drop(store);

        assert_eq!(texts(&dir), ["valid"]);
        for (name, bytes) in &bad {
            let kept = fs::read(dir.join(format!("{name}{SUFFIX}"))).unwrap();
            assert_eq!(&kept, bytes, "{name} is left as it was");
        }
        assert!(dir.join("notes.txt").exists() && dir.join("valid-text").exists());
        assert!(!dir.join(&temp).exists(), "a dead session's temp is swept");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_write_never_touches_the_document_file_and_stays_in_the_folder() {
        let root = folder("confined");
        let docs = root.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let file = docs.join("note.md");
        fs::write(&file, "original").unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let mut document = Document::open(&file).unwrap();
        document.insert("edit ");

        let store = RecoveryStore::new(root.join("recovery"));
        assert!(store.slot().capture(&document).unwrap().write().unwrap());

        assert_eq!(fs::read_to_string(&file).unwrap(), "original");
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        assert_eq!(names(&docs), ["note.md"]);
        assert_eq!(names(&root), ["docs", "recovery"]);
        let snapshots = names(&root.join("recovery"));
        assert_eq!(snapshots.len(), 1);
        assert!(snapshots[0].ends_with(SUFFIX), "{snapshots:?}");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_relative_document_path_is_stored_absolute() {
        let dir = folder("relative");
        let document =
            Document::recovered(Some(PathBuf::from("notes/today.md")), None, None, "text");
        let store = RecoveryStore::new(&dir);
        assert!(store.slot().capture(&document).unwrap().write().unwrap());
        drop(store);

        let expected = std::env::current_dir().unwrap().join("notes/today.md");
        assert_eq!(restorable(&dir), [(Some(expected), "text".to_owned())]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_recovered_snapshot_survives_until_discarded() {
        let dir = folder("second-crash");
        let store = RecoveryStore::new(&dir);
        assert!(
            store
                .slot()
                .capture(&edited("draft"))
                .unwrap()
                .write()
                .unwrap()
        );
        drop(store);

        let mut first = RecoveryStore::new(&dir).recover().unwrap().recovered;
        assert_eq!(first.len(), 1);
        let Recovered {
            mut document, slot, ..
        } = first.remove(0);
        assert!(
            !slot.capture(&document).unwrap().write().unwrap(),
            "an unedited recovered document is already on disk"
        );
        assert_eq!(
            snapshot_texts(&dir),
            ["draft"],
            "a second crash still has it"
        );

        document.insert("more ");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["more draft"]);

        slot.discard(document.version()).unwrap();
        assert!(snapshot_texts(&dir).is_empty());
        fs::remove_dir_all(dir).ok();
    }

    /// (title, path, text) of what the next launch restores.
    fn reopened(dir: &Path) -> Vec<(String, Option<PathBuf>, String)> {
        let mut found: Vec<_> = RecoveryStore::new(dir)
            .recover()
            .unwrap()
            .recovered
            .into_iter()
            .map(|Recovered { document, .. }| {
                let path = document.path().map(Path::to_path_buf);
                (document.title(), path, document.text())
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_file_changed_or_deleted_after_the_snapshot_restores_as_an_unbound_copy() {
        let dir = folder("changed");
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let [same, changed, touched, deleted] =
            ["same.md", "changed.md", "touched.md", "deleted.md"].map(|name| docs.join(name));
        let store = RecoveryStore::new(dir.join("recovery"));
        for file in [&same, &changed, &touched, &deleted] {
            fs::write(file, "on disk").unwrap();
            let mut document = Document::open(file).unwrap();
            document.insert("unsaved ");
            assert!(store.slot().capture(&document).unwrap().write().unwrap());
        }
        drop(store);

        fs::write(&changed, "edited elsewhere after the crash").unwrap();
        let later =
            fs::metadata(&touched).unwrap().modified().unwrap() + std::time::Duration::from_secs(5);
        fs::write(&touched, "ON DISK").unwrap();
        fs::File::options()
            .write(true)
            .open(&touched)
            .unwrap()
            .set_modified(later)
            .unwrap();
        fs::remove_file(&deleted).unwrap();

        let text = || "unsaved on disk".to_owned();
        assert_eq!(
            reopened(&dir.join("recovery")),
            [
                ("changed.md (recovered)".to_owned(), None, text()),
                ("deleted.md (recovered)".to_owned(), None, text()),
                ("same.md".to_owned(), Some(same), text()),
                ("touched.md (recovered)".to_owned(), None, text()),
            ]
        );
        assert_eq!(
            fs::read_to_string(&changed).unwrap(),
            "edited elsewhere after the crash"
        );
        assert_eq!(fs::read_to_string(&touched).unwrap(), "ON DISK");
        assert!(!deleted.exists());
        fs::remove_dir_all(dir).ok();
    }

    /// Snapshot each document, let that Tern die, and return what the next
    /// launch reopens, in the documents' order.
    fn crash_and_relaunch(documents: &[&Document], recovery: &Path) -> Vec<Recovered> {
        let store = RecoveryStore::new(recovery);
        for document in documents {
            assert!(store.slot().capture(document).unwrap().write().unwrap());
        }
        drop(store);
        let recovered = RecoveryStore::new(recovery).recover().unwrap().recovered;
        assert_eq!(recovered.len(), documents.len());
        recovered
    }

    fn open_edited(file: &Path) -> Document {
        let mut document = Document::open(file).unwrap();
        document.insert("unsaved ");
        document
    }

    #[test]
    fn an_outside_change_before_the_last_snapshot_is_never_overwritten_after_recovery() {
        let dir = folder("changed-before-snapshot");
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let [after_open, after_save] = ["after-open.md", "after-save.md"].map(|n| docs.join(n));
        for file in [&after_open, &after_save] {
            fs::write(file, "on disk").unwrap();
        }
        let opened = open_edited(&after_open);
        let mut saved = open_edited(&after_save);
        saved.save().unwrap();
        saved.insert("more ");
        let outside = "edited in another app before the crash";
        for file in [&after_open, &after_save] {
            fs::write(file, outside).unwrap();
        }

        let recovered = crash_and_relaunch(&[&opened, &saved], &dir.join("recovery"));
        for Recovered {
            mut document, copy, ..
        } in recovered
        {
            let title = document.title();
            assert!(title.ends_with(".md (recovered)"), "{title}");
            assert_eq!(copy, Some(CopyReason::FileChanged), "{title}");
            assert!(document.save().is_err(), "{title}: ⌘S has no file to write");
        }
        for file in [&after_open, &after_save] {
            assert_eq!(fs::read_to_string(file).unwrap(), outside);
        }
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_outside_change_after_the_crash_opens_a_recovered_copy() {
        let dir = folder("changed-after-crash");
        let file = dir.join("note.md");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, "on disk").unwrap();
        let mut document = open_edited(&file);
        document.save().unwrap();
        document.insert("more ");
        let store = RecoveryStore::new(dir.join("recovery"));
        assert!(store.slot().capture(&document).unwrap().write().unwrap());
        drop(store);

        fs::write(&file, "edited in another app after the crash").unwrap();
        let [found] = <[Recovered; 1]>::try_from(
            RecoveryStore::new(dir.join("recovery"))
                .recover()
                .unwrap()
                .recovered,
        )
        .ok()
        .unwrap();
        assert_eq!(found.document.title(), "note.md (recovered)");
        assert_eq!(found.document.path(), None);
        assert_eq!(found.copy, Some(CopyReason::FileChanged));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "edited in another app after the crash"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_unchanged_file_binds_and_saves_without_asking() {
        let dir = folder("unchanged-binds");
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let [opened, saved] = ["opened.md", "saved.md"].map(|n| docs.join(n));
        for file in [&opened, &saved] {
            fs::write(file, "on disk").unwrap();
        }
        let first = open_edited(&opened);
        let mut second = open_edited(&saved);
        second.save().unwrap();
        second.insert("more ");

        let recovered = crash_and_relaunch(&[&first, &second], &dir.join("recovery"));
        for Recovered {
            mut document, copy, ..
        } in recovered
        {
            let file = document.path().unwrap().to_path_buf();
            assert_eq!(copy, None);
            assert_eq!(
                document.title(),
                file.file_name().unwrap().to_str().unwrap()
            );
            document.save().unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), document.text());
        }
        assert_eq!(fs::read_to_string(&opened).unwrap(), "unsaved on disk");
        assert_eq!(fs::read_to_string(&saved).unwrap(), "unsaved more on disk");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_recovered_window_asks_before_overwriting_an_outside_change_made_after_launch() {
        let dir = folder("changed-after-launch");
        let file = dir.join("note.md");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, "on disk").unwrap();
        let [
            Recovered {
                mut document, copy, ..
            },
        ] = <[Recovered; 1]>::try_from(crash_and_relaunch(
            &[&open_edited(&file)],
            &dir.join("recovery"),
        ))
        .ok()
        .unwrap();
        assert_eq!(copy, None);

        fs::write(&file, "edited in another app after launch").unwrap();
        assert!(matches!(document.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "edited in another app after launch"
        );
        document.save_force().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "unsaved on disk");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_file_deleted_before_the_snapshot_binds_and_a_file_that_appears_later_is_a_change() {
        let dir = folder("deleted-before-snapshot");
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let [kept_gone, reappears] = ["gone.md", "back.md"].map(|n| docs.join(n));
        let mut documents = Vec::new();
        for file in [&kept_gone, &reappears] {
            fs::write(file, "on disk").unwrap();
            documents.push(open_edited(file));
            fs::remove_file(file).unwrap();
        }

        let recovered =
            crash_and_relaunch(&documents.iter().collect::<Vec<_>>(), &dir.join("recovery"));
        let mut recovered: Vec<Document> = recovered
            .into_iter()
            .map(|Recovered { document, copy, .. }| {
                assert_eq!(copy, None);
                document
            })
            .collect();
        recovered.sort_by_key(Document::title);
        let [back, gone] = <[Document; 2]>::try_from(recovered).ok().unwrap();
        assert_eq!(back.path(), Some(reappears.as_path()));
        assert_eq!(gone.path(), Some(kept_gone.as_path()));

        let mut gone = gone;
        gone.save().unwrap();
        assert_eq!(fs::read_to_string(&kept_gone).unwrap(), "unsaved on disk");
        let mut back = back;
        fs::write(&reappears, "made by another app after launch").unwrap();
        assert!(matches!(back.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(
            fs::read_to_string(&reappears).unwrap(),
            "made by another app after launch"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_outside_change_that_keeps_the_modification_time_opens_a_recovered_copy() {
        let dir = folder("same-mtime");
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let files = ["recreated.md", "replaced.md", "resized.md"].map(|n| docs.join(n));
        let [recreated, replaced, resized] = &files;
        for file in &files {
            fs::write(file, "on disk").unwrap();
        }
        let documents = files.each_ref().map(|file| open_edited(file));
        let modified = |file: &Path| fs::metadata(file).unwrap().modified().unwrap();
        let set_modified = |file: &Path, time| {
            File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        let (replaced_at, resized_at) = (modified(replaced), modified(resized));
        fs::remove_file(recreated).unwrap();
        let store = RecoveryStore::new(dir.join("recovery"));
        for document in &documents {
            assert!(store.slot().capture(document).unwrap().write().unwrap());
        }
        drop(store);

        fs::write(recreated, "made again before launch").unwrap();
        let temp = docs.join("replacement.tmp");
        fs::write(&temp, "ON DISK").unwrap();
        set_modified(&temp, replaced_at);
        fs::rename(&temp, replaced).unwrap();
        fs::write(resized, "on disk, longer").unwrap();
        set_modified(resized, resized_at);
        assert_eq!(modified(replaced), replaced_at);
        assert_eq!(modified(resized), resized_at);

        let mut found: Vec<_> = RecoveryStore::new(dir.join("recovery"))
            .recover()
            .unwrap()
            .recovered
            .into_iter()
            .map(|Recovered { document, copy, .. }| {
                (document.title(), document.path().is_none(), copy)
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let copy = |name: &str| {
            (
                format!("{name} (recovered)"),
                true,
                Some(CopyReason::FileChanged),
            )
        };
        assert_eq!(
            found,
            [
                copy("recreated.md"),
                copy("replaced.md"),
                copy("resized.md")
            ]
        );
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_could_not_be_checked_at_the_snapshot_never_binds() {
        let dir = folder("unchecked");
        let parent = dir.join("docs");
        fs::create_dir_all(&parent).unwrap();
        let file = parent.join("note.md");
        fs::write(&file, "on disk").unwrap();
        let document = open_edited(&file);
        fs::remove_dir_all(&parent).unwrap();
        fs::write(&parent, "a file where the folder was").unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        let store = RecoveryStore::new(dir.join("recovery"));
        assert!(store.slot().capture(&document).unwrap().write().unwrap());
        drop(store);

        fs::remove_file(&parent).unwrap();
        let [found] = <[Recovered; 1]>::try_from(
            RecoveryStore::new(dir.join("recovery"))
                .recover()
                .unwrap()
                .recovered,
        )
        .ok()
        .unwrap();
        assert_eq!(found.document.title(), "note.md (recovered)");
        assert_eq!(found.document.path(), None);
        assert_eq!(found.copy, Some(CopyReason::WasCopy));
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_still_binds_after_a_restart_renumbers_the_volume() {
        let dir = folder("renumbered-volume");
        let file = dir.join("note.md");
        let recovery = dir.join("recovery");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, "on disk").unwrap();
        let store = RecoveryStore::new(&recovery);
        assert!(
            store
                .slot()
                .capture(&open_edited(&file))
                .unwrap()
                .write()
                .unwrap()
        );
        drop(store);

        let [snapshot] = <[PathBuf; 1]>::try_from(
            names(&recovery)
                .into_iter()
                .map(|name| recovery.join(name))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let bytes = fs::read(&snapshot).unwrap();
        let header_end = MAGIC.len()
            + bytes[MAGIC.len()..]
                .iter()
                .position(|&b| b == b'\n')
                .unwrap();
        let header = std::str::from_utf8(&bytes[MAGIC.len()..header_end]).unwrap();
        let (lengths, binding) = header.rsplit_once(' ').unwrap();
        let mut fields: Vec<u64> = binding.split(':').map(|f| f.parse().unwrap()).collect();
        fields[2] += 1;
        let binding = fields
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(":");
        let mut renumbered = bytes[..MAGIC.len()].to_vec();
        renumbered.extend_from_slice(format!("{lengths} {binding}").as_bytes());
        renumbered.extend_from_slice(&bytes[header_end..]);
        fs::write(&snapshot, renumbered).unwrap();

        let [
            Recovered {
                mut document, copy, ..
            },
        ] = <[Recovered; 1]>::try_from(RecoveryStore::new(&recovery).recover().unwrap().recovered)
            .ok()
            .unwrap();
        assert_eq!(copy, None);
        assert_eq!(document.path(), Some(file.as_path()));
        assert_eq!(document.text(), "unsaved on disk");
        document.insert("more ");
        document
            .save()
            .expect("the file is unchanged, so ⌘S writes it without asking");
        assert_eq!(fs::read_to_string(&file).unwrap(), "more unsaved on disk");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_recovered_copy_stays_a_copy_after_another_crash() {
        let dir = folder("copy-again");
        let file = dir.join("note.md");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, "on disk").unwrap();
        let mut document = Document::open(&file).unwrap();
        document.insert("unsaved ");
        let recovery = dir.join("recovery");
        let store = RecoveryStore::new(&recovery);
        assert!(store.slot().capture(&document).unwrap().write().unwrap());
        drop(store);
        fs::write(&file, "edited elsewhere").unwrap();

        let store = RecoveryStore::new(&recovery);
        let Recovered {
            mut document, slot, ..
        } = store.recover().unwrap().recovered.remove(0);
        document.insert("more ");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        drop((store, slot));

        assert_eq!(
            reopened(&recovery),
            [(
                "note.md (recovered)".to_owned(),
                None,
                "more unsaved on disk".to_owned()
            )]
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_recovered_copy_of_a_missing_file_stays_a_copy_after_another_crash() {
        let dir = folder("missing-copy-again");
        let file = dir.join("note.md");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, "on disk").unwrap();
        let recovery = dir.join("recovery");
        let store = RecoveryStore::new(&recovery);
        assert!(
            store
                .slot()
                .capture(&open_edited(&file))
                .unwrap()
                .write()
                .unwrap()
        );
        drop(store);
        fs::remove_file(&file).unwrap();

        let store = RecoveryStore::new(&recovery);
        let Recovered {
            mut document,
            slot,
            copy,
        } = store.recover().unwrap().recovered.remove(0);
        assert_eq!(copy, Some(CopyReason::FileChanged));
        assert_eq!(document.path(), None);
        document.insert("more ");
        assert!(!file.exists());
        assert!(slot.capture(&document).unwrap().write().unwrap());
        drop((store, slot));

        assert_eq!(
            reopened(&recovery),
            [(
                "note.md (recovered)".to_owned(),
                None,
                "more unsaved on disk".to_owned()
            )]
        );
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_file_that_cannot_be_checked_at_launch_opens_a_recovered_copy() {
        let dir = folder("unchecked-at-launch");
        let parent = dir.join("docs");
        fs::create_dir_all(&parent).unwrap();
        let file = parent.join("note.md");
        fs::write(&file, "on disk").unwrap();
        let document = open_edited(&file);
        fs::remove_file(&file).unwrap();
        let store = RecoveryStore::new(dir.join("recovery"));
        assert!(store.slot().capture(&document).unwrap().write().unwrap());
        drop(store);
        fs::remove_dir_all(&parent).unwrap();
        fs::write(&parent, "a file where the folder was").unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );

        let [found] = <[Recovered; 1]>::try_from(
            RecoveryStore::new(dir.join("recovery"))
                .recover()
                .unwrap()
                .recovered,
        )
        .ok()
        .unwrap();
        assert_eq!(found.document.title(), "note.md (recovered)");
        assert_eq!(found.document.path(), None);
        assert_eq!(found.copy, Some(CopyReason::FileChanged));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_recovered_copy_says_it_was_a_copy_even_when_another_snapshot_binds() {
        let dir = folder("copy-reason");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.md");
        fs::write(&file, "on disk").unwrap();
        let recovery = dir.join("recovery");
        let mut bound = Document::open(&file).unwrap();
        bound.insert("bound ");
        let copy = Document::recovered(None, Some(file.clone()), None, "copy");

        // Two crashed Terns: the older had the file open, the newer held a
        // recovered copy of it.
        let now = SystemTime::now();
        for (document, age) in [(&bound, 60), (&copy, 30)] {
            let slot = RecoveryStore::new(&recovery).slot();
            assert!(slot.capture(document).unwrap().write().unwrap());
            File::options()
                .write(true)
                .open(slot.file())
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age))
                .unwrap();
        }

        let found: Vec<_> = RecoveryStore::new(&recovery)
            .recover()
            .unwrap()
            .recovered
            .into_iter()
            .map(|Recovered { document, copy, .. }| (document.title(), document.text(), copy))
            .collect();
        assert_eq!(
            found,
            [
                ("note.md".to_owned(), "bound on disk".to_owned(), None),
                (
                    "note.md (recovered)".to_owned(),
                    "copy".to_owned(),
                    Some(CopyReason::WasCopy)
                ),
            ]
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_second_running_tern_leaves_the_first_ones_snapshots_and_temps_alone() {
        let dir = folder("live");
        let first = RecoveryStore::new(&dir);
        let slot = first.slot();
        let mut document = edited("draft");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        document.insert(" more");
        let in_flight = slot.capture(&document).unwrap();
        let temp = in_flight.stage().unwrap();

        assert!(
            RecoveryStore::new(&dir)
                .recover()
                .unwrap()
                .recovered
                .is_empty(),
            "the first Tern is still running"
        );
        assert!(in_flight.commit(temp).unwrap(), "its staged write lands");
        assert_eq!(snapshot_texts(&dir), ["draft more"]);

        drop((first, slot));
        assert_eq!(texts(&dir), ["draft more"], "recovered once it is gone");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_tern_still_taking_its_lock_keeps_its_files() {
        let dir = folder("locking");
        fs::create_dir_all(&dir).unwrap();
        let other = RecoveryStore::new(&dir);
        let staged = format!(".{}{LOCK_SUFFIX}.new", other.session.id);
        fs::write(dir.join(&staged), "").unwrap();

        // The listing shows the other Tern's staged lock, then that Tern
        // finishes locking and writes a snapshot, then the listing goes on.
        let listing = std::iter::once(staged).chain(
            std::iter::once_with(|| {
                let draft = other.slot().capture(&edited("draft")).unwrap();
                assert!(draft.write().unwrap());
                fs::read_dir(&dir)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect::<Vec<_>>()
            })
            .flatten(),
        );
        let scanner = RecoveryStore::new(&dir);
        assert!(
            scanner
                .recover_from(listing.map(Ok))
                .unwrap()
                .recovered
                .is_empty(),
            "the other Tern is running"
        );
        assert_eq!(snapshot_texts(&dir), ["draft"]);
        assert!(
            lock_file(&dir, &other.session.id).exists(),
            "its lock is left alone"
        );

        drop((other, scanner));
        assert_eq!(texts(&dir), ["draft"], "recovered once it is gone");
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn only_the_newest_snapshot_of_a_file_binds_to_it() {
        let dir = folder("same-file");
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let file = docs.join("doc.md");
        fs::write(&file, "on disk").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&docs, &link).unwrap();
        let recovery = dir.join("recovery");

        // Three Terns crashed with unsaved changes to doc.md. The newest
        // opened it through a symlink.
        let now = SystemTime::now();
        for (path, edit, age) in [
            (file.clone(), "oldest ", 90),
            (link.join("doc.md"), "newest ", 30),
            (file.clone(), "older ", 60),
        ] {
            let mut document = Document::open(&path).unwrap();
            document.insert(edit);
            let slot = RecoveryStore::new(&recovery).slot();
            assert!(slot.capture(&document).unwrap().write().unwrap());
            File::options()
                .write(true)
                .open(slot.file())
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age))
                .unwrap();
        }

        let found: Vec<_> = RecoveryStore::new(&recovery)
            .recover()
            .unwrap()
            .recovered
            .into_iter()
            .map(|Recovered { document, copy, .. }| {
                let path = document.path().map(Path::to_path_buf);
                (document.title(), path, document.text(), copy)
            })
            .collect();
        let older = |text: &str| {
            let title = "doc.md (recovered)".to_owned();
            (
                title,
                None,
                text.to_owned(),
                Some(CopyReason::NewerSnapshot),
            )
        };
        assert_eq!(
            found,
            [
                older("oldest on disk"),
                older("older on disk"),
                (
                    "doc.md".to_owned(),
                    Some(link.join("doc.md")),
                    "newest on disk".to_owned(),
                    None
                ),
            ]
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "on disk");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn only_the_newest_snapshot_of_a_missing_file_binds_to_it_however_it_was_spelled() {
        let dir = folder("same-missing-file");
        fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("doc.md");
        let recovery = dir.join("recovery");

        // Two Terns had doc.md open, one through sub/.., when it was deleted.
        // Both crashed with unsaved changes.
        let now = SystemTime::now();
        for (path, edit, age) in [
            (dir.join("sub/../doc.md"), "older", 60),
            (file.clone(), "newer", 30),
        ] {
            fs::write(&file, "").unwrap();
            let mut document = Document::open(&path).unwrap();
            document.insert(edit);
            fs::remove_file(&file).unwrap();
            let slot = RecoveryStore::new(&recovery).slot();
            assert!(slot.capture(&document).unwrap().write().unwrap());
            File::options()
                .write(true)
                .open(slot.file())
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age))
                .unwrap();
        }

        let scan = RecoveryStore::new(&recovery).recover().unwrap();
        assert_eq!(
            shown(&scan),
            [
                (None, "older".to_owned(), Some(CopyReason::NewerSnapshot)),
                (Some(file.as_path()), "newer".to_owned(), None),
            ]
        );
        assert!(!file.exists());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_newest_snapshot_whose_file_changed_says_so_when_an_older_one_binds() {
        let dir = folder("newest-changed");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("doc.md");
        let recovery = dir.join("recovery");

        // One Tern made changes while doc.md was deleted, another after it
        // came back. It was deleted again before launch.
        let now = SystemTime::now();
        for (edit, age) in [("older", 60), ("newer", 30)] {
            fs::write(&file, "").unwrap();
            let mut document = Document::open(&file).unwrap();
            document.insert(edit);
            if edit == "older" {
                fs::remove_file(&file).unwrap();
            }
            let slot = RecoveryStore::new(&recovery).slot();
            assert!(slot.capture(&document).unwrap().write().unwrap());
            File::options()
                .write(true)
                .open(slot.file())
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age))
                .unwrap();
        }
        fs::remove_file(&file).unwrap();

        let scan = RecoveryStore::new(&recovery).recover().unwrap();
        assert_eq!(
            shown(&scan),
            [
                (Some(file.as_path()), "older".to_owned(), None),
                (None, "newer".to_owned(), Some(CopyReason::FileChanged)),
            ]
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_older_snapshot_whose_file_changed_says_a_newer_one_binds_it() {
        let dir = folder("older-changed");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("doc.md");
        let recovery = dir.join("recovery");

        // The file changed on disk between two Terns' changes to it.
        let now = SystemTime::now();
        for (on_disk, edit, age) in [("a", "older ", 60), ("bb", "newer ", 30)] {
            fs::write(&file, on_disk).unwrap();
            let mut document = Document::open(&file).unwrap();
            document.insert(edit);
            let slot = RecoveryStore::new(&recovery).slot();
            assert!(slot.capture(&document).unwrap().write().unwrap());
            File::options()
                .write(true)
                .open(slot.file())
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age))
                .unwrap();
        }

        let scan = RecoveryStore::new(&recovery).recover().unwrap();
        assert_eq!(
            shown(&scan),
            [
                (None, "older a".to_owned(), Some(CopyReason::NewerSnapshot)),
                (Some(file.as_path()), "newer bb".to_owned(), None),
            ]
        );
        fs::remove_dir_all(dir).ok();
    }

    /// Whether `a` and `b` in `dir` name one file on its volume.
    fn one_file(dir: &Path, a: &str, b: &str) -> bool {
        fs::write(dir.join(a), "").unwrap();
        let one = dir.join(b).exists();
        fs::remove_file(dir.join(a)).unwrap();
        one
    }

    #[test]
    fn only_one_snapshot_of_a_missing_file_binds_to_it_whatever_case_or_normalization_named_it() {
        for (test, older, newer) in [
            ("case", "DOC.md", "doc.md"),
            ("normalization", "cafe\u{301}.md", "caf\u{e9}.md"),
        ] {
            let dir = folder(&format!("missing-file-{test}"));
            fs::create_dir_all(&dir).unwrap();
            let recovery = dir.join("recovery");
            let one = one_file(&dir, older, newer);

            // Two Terns had the file open under two spellings when it was
            // deleted. Both crashed with unsaved changes.
            let now = SystemTime::now();
            for (name, edit, age) in [(older, "older", 60), (newer, "newer", 30)] {
                let path = dir.join(name);
                fs::write(&path, "").unwrap();
                let mut document = Document::open(&path).unwrap();
                document.insert(edit);
                fs::remove_file(&path).unwrap();
                let slot = RecoveryStore::new(&recovery).slot();
                assert!(slot.capture(&document).unwrap().write().unwrap());
                File::options()
                    .write(true)
                    .open(slot.file())
                    .unwrap()
                    .set_modified(now - std::time::Duration::from_secs(age))
                    .unwrap();
            }

            let scan = RecoveryStore::new(&recovery).recover().unwrap();
            let (older, newer) = (dir.join(older), dir.join(newer));
            let older = if one {
                (None, "older".to_owned(), Some(CopyReason::NewerSnapshot))
            } else {
                (Some(older.as_path()), "older".to_owned(), None)
            };
            assert_eq!(
                shown(&scan),
                [older, (Some(newer.as_path()), "newer".to_owned(), None)],
                "{test}, one file: {one}"
            );
            fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn a_missing_file_named_relative_to_the_working_folder_matches_its_full_path() {
        let name = format!("tern-missing-{}.md", std::process::id());
        let full = std::env::current_dir().unwrap().join(&name);
        assert!(!full.exists());
        assert_eq!(FileKey::of(Path::new(&name)), FileKey::of(&full));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_volume_that_tells_case_apart_still_matches_normalization() {
        let key = |name: &str, ignores| fold(name, ignores).unwrap();
        let normalization = Ignores::Normalization;
        assert_eq!(
            key("cafe\u{301}.md", normalization),
            key("caf\u{e9}.md", normalization)
        );
        assert_ne!(key("DOC.md", normalization), key("doc.md", normalization));
        let both = Ignores::CaseAndNormalization;
        assert_eq!(key("CAFE\u{301}.MD", both), key("caf\u{e9}.md", both));
        assert_ne!(key("a\u{200d}b.md", both), key("ab.md", both));
        let hfs = Ignores::HfsCaseAndNormalization;
        assert_eq!(key("CAFE\u{301}.MD", hfs), key("caf\u{e9}.md", hfs));
        for skipped in [
            '\u{200c}', '\u{200f}', '\u{202a}', '\u{202e}', '\u{206a}', '\u{206f}', '\u{feff}',
        ] {
            assert_eq!(
                key(&format!("A{skipped}B.md"), hfs),
                key("ab.md", hfs),
                "{skipped:?}"
            );
        }
        for kept in [
            '\u{200b}', '\u{2010}', '\u{2029}', '\u{202f}', '\u{2069}', '\u{2070}', '\u{fefe}',
        ] {
            assert_ne!(
                key(&format!("a{kept}b.md"), hfs),
                key("ab.md", hfs),
                "{kept:?}"
            );
        }
    }

    #[test]
    fn a_file_created_or_deleted_while_its_snapshot_is_checked_does_not_bind() {
        let dir = folder("changed-while-checked");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("doc.md");
        let snapshot = |binding| Snapshot {
            path: Some(file.clone()),
            binding: Some(binding),
            text: String::new(),
        };
        let key = |found: Option<(FileKey, Option<DiskStamp>)>| found.map(|(key, _)| key);

        let missing = snapshot(Binding::Missing(None));
        assert_eq!(
            key(missing.unchanged_file(FileKey::of)),
            Some(FileKey::of(&file))
        );
        let created = missing.unchanged_file(|path| {
            fs::write(path, "").unwrap();
            FileKey::of(path)
        });
        assert_eq!(key(created), None);

        let present = snapshot(Binding::File(DiskStamp::read(&file).unwrap()));
        assert_eq!(
            key(present.unchanged_file(FileKey::of)),
            Some(FileKey::of(&file))
        );
        let deleted = present.unchanged_file(|path| {
            fs::remove_file(path).unwrap();
            FileKey::of(path)
        });
        assert_eq!(key(deleted), None);
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_names_on_a_volume_that_tells_case_apart_stay_apart() {
        // devfs tells case apart and is on every Mac.
        let dev = Path::new("/dev");
        let name = format!("tern-missing-{}", std::process::id());
        assert!(!dev.join(&name).exists());
        assert_ne!(
            FileKey::of(&dev.join(&name)),
            FileKey::of(&dev.join(name.to_uppercase()))
        );
    }

    /// A disk image attached for one test, detached when dropped.
    #[cfg(target_os = "macos")]
    struct Volume {
        dir: PathBuf,
        mount: PathBuf,
    }

    #[cfg(target_os = "macos")]
    impl Volume {
        fn attach(name: &str, fs_name: &str) -> Self {
            let dir = folder(&format!("volume-{name}"));
            fs::create_dir_all(&dir).unwrap();
            let image = dir.join("volume.dmg");
            let mount = dir.join("mount");
            let hdiutil = |args: &[&std::ffi::OsStr]| {
                let status =
                    crate::spawning(|| std::process::Command::new("hdiutil").args(args).status())
                        .unwrap();
                assert!(status.success(), "hdiutil {args:?}");
            };
            hdiutil(&[
                "create".as_ref(),
                "-quiet".as_ref(),
                "-size".as_ref(),
                "20m".as_ref(),
                "-fs".as_ref(),
                fs_name.as_ref(),
                "-volname".as_ref(),
                format!("tern-{name}").as_ref(),
                image.as_os_str(),
            ]);
            let volume = Self { dir, mount };
            hdiutil(&[
                "attach".as_ref(),
                "-quiet".as_ref(),
                "-nobrowse".as_ref(),
                "-mountpoint".as_ref(),
                volume.mount.as_os_str(),
                image.as_os_str(),
            ]);
            volume
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for Volume {
        fn drop(&mut self) {
            if self.mount.exists() {
                crate::spawning(|| {
                    std::process::Command::new("hdiutil")
                        .args(["detach".as_ref(), "-quiet".as_ref(), self.mount.as_os_str()])
                        .status()
                })
                .ok();
            }
            fs::remove_dir_all(&self.dir).ok();
        }
    }

    /// Whether `a` and `b` are one file, by device and inode.
    #[cfg(target_os = "macos")]
    fn same_file(a: &Path, b: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let (a, b) = (fs::metadata(a).unwrap(), fs::metadata(b).unwrap());
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "attaches disk images with hdiutil"]
    fn file_keys_match_when_the_volume_names_one_file() {
        let case_sensitive_apfs = Volume::attach("cs-apfs", "Case-sensitive APFS");
        let hfs = Volume::attach("hfs", "HFS+");
        let case_sensitive_hfs = Volume::attach("cs-hfs", "Case-sensitive HFS+");
        let default = folder("volume-default");
        fs::create_dir_all(&default).unwrap();
        // A missing name can only be folded, not looked up, and HFS+ folds
        // fewer characters than CoreFoundation. There a shared key is allowed
        // for two names the volume keeps apart.
        for (volume, missing_exact) in [
            (default.as_path(), true),
            (case_sensitive_apfs.mount.as_path(), true),
            (hfs.mount.as_path(), false),
            (case_sensitive_hfs.mount.as_path(), true),
        ] {
            for (i, (a, b)) in [
                ("DOC.md", "doc.md"),
                ("cafe\u{301}.md", "caf\u{e9}.md"),
                ("Stra\u{df}e.md", "strasse.md"),
                ("\u{b5}.md", "\u{3bc}.md"),
                ("ab.md", "a\u{200d}b.md"),
                ("ab.md", "a\u{feff}b.md"),
            ]
            .into_iter()
            .enumerate()
            {
                let dir = volume.join(format!("existing-{i}"));
                fs::create_dir_all(&dir).unwrap();
                let (a_path, b_path) = (dir.join(a), dir.join(b));
                fs::write(&a_path, "").unwrap();
                if !b_path.exists() {
                    fs::write(&b_path, "").unwrap();
                }
                assert_eq!(
                    FileKey::of(&a_path) == FileKey::of(&b_path),
                    same_file(&a_path, &b_path),
                    "existing {a:?} and {b:?} on {volume:?}"
                );

                let dir = volume.join(format!("missing-{i}"));
                fs::create_dir_all(&dir).unwrap();
                let one = one_file(&dir, a, b);
                let same_key = FileKey::of(&dir.join(a)) == FileKey::of(&dir.join(b));
                assert!(
                    same_key == one || (!missing_exact && same_key),
                    "missing {a:?} and {b:?} on {volume:?}: one file {one}, same key {same_key}"
                );

                let dir = volume.join(format!("only-{i}"));
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(b), "").unwrap();
                assert_eq!(
                    FileKey::of(&dir.join(a)) == FileKey::of(&dir.join(b)),
                    dir.join(a).exists(),
                    "{a:?} beside {b:?} on {volume:?}"
                );
            }
        }
        fs::remove_dir_all(default).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_system_that_cannot_lock_lets_every_tern_go_ahead() {
        let failed = |errno, local| lock_failed(io::Error::from_raw_os_error(errno), || local).ok();
        for errno in [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EBADF] {
            assert_eq!(failed(errno, true), Some(true), "errno {errno}");
        }
        assert_eq!(failed(libc::ENOLCK, false), Some(true), "a network mount");
        assert_eq!(
            failed(libc::ENOLCK, true),
            None,
            "a local disk out of lock records for now"
        );
        assert_eq!(
            failed(libc::EWOULDBLOCK, true),
            Some(false),
            "another Tern holds it"
        );
        assert_eq!(failed(libc::EIO, true), None);
    }

    #[test]
    fn a_lock_that_cannot_be_probed_reads_as_a_running_tern() {
        assert_eq!(probed(Ok(true)), Liveness::Gone);
        assert_eq!(
            probed(Ok(false)),
            Liveness::Running,
            "another Tern holds it"
        );
        let out_of_locks = io::Error::from_raw_os_error(libc::ENOLCK);
        assert_eq!(probed(Err(out_of_locks)), Liveness::Running);
    }

    #[cfg(unix)]
    #[test]
    fn the_temp_folder_is_a_local_disk() {
        let dir = folder("local");
        fs::create_dir_all(&dir).unwrap();
        let file = File::create(dir.join("probe")).unwrap();
        assert!(on_local_disk(&file));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_folder_deleted_while_running_is_made_again_by_the_next_write() {
        let dir = folder("deleted");
        let store = RecoveryStore::new(&dir);
        let slot = store.slot();
        let mut document = edited("draft");
        assert!(slot.capture(&document).unwrap().write().unwrap());

        fs::remove_dir_all(&dir).unwrap();
        document.insert(" more");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        let other_window = store.slot().capture(&edited("other window")).unwrap();
        assert!(other_window.write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["draft more", "other window"]);
        assert!(
            RecoveryStore::new(&dir)
                .recover()
                .unwrap()
                .recovered
                .is_empty(),
            "its Tern is still running"
        );

        drop((store, slot));
        let mut recovered = texts(&dir);
        recovered.sort();
        assert_eq!(recovered, ["draft more", "other window"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_folder_deleted_under_two_running_terns_leaves_neither_unlocked() {
        let dir = folder("deleted-two");
        let a = RecoveryStore::new(&dir);
        let b = RecoveryStore::new(&dir);
        let (a_slot, b_slot) = (a.slot(), b.slot());
        let mut a_doc = edited("a");
        let mut b_doc = edited("b");
        assert!(a_slot.capture(&a_doc).unwrap().write().unwrap());
        assert!(b_slot.capture(&b_doc).unwrap().write().unwrap());

        // B makes the folder again, so A's next write finds it in place.
        fs::remove_dir_all(&dir).unwrap();
        b_doc.insert(" more");
        assert!(b_slot.capture(&b_doc).unwrap().write().unwrap());
        a_doc.insert(" more");
        assert!(a_slot.capture(&a_doc).unwrap().write().unwrap());
        assert!(
            RecoveryStore::new(&dir)
                .recover()
                .unwrap()
                .recovered
                .is_empty(),
            "both Terns are still running"
        );
        assert_eq!(snapshot_texts(&dir), ["a more", "b more"]);

        drop((a, a_slot, b, b_slot));
        let mut recovered = texts(&dir);
        recovered.sort();
        assert_eq!(recovered, ["a more", "b more"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_deleted_folder_gets_every_unsaved_window_back_at_the_next_write() {
        let dir = folder("deleted-unedited");
        let store = RecoveryStore::new(&dir);
        let (one, two) = (store.slot(), store.slot());
        let mut first = edited("window one");
        assert!(one.capture(&first).unwrap().write().unwrap());
        assert!(two.capture(&edited("window two")).unwrap().write().unwrap());

        fs::remove_dir_all(&dir).unwrap();
        first.insert(" more");
        assert!(one.capture(&first).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["window one more", "window two"]);

        // Tern dies with window two never edited again.
        drop((store, one, two));
        let mut recovered = texts(&dir);
        recovered.sort();
        assert_eq!(recovered, ["window one more", "window two"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_recovered_window_left_unedited_survives_a_deleted_folder() {
        let dir = folder("deleted-recovered");
        let dead = RecoveryStore::new(&dir);
        assert!(
            dead.slot()
                .capture(&edited("crashed"))
                .unwrap()
                .write()
                .unwrap()
        );
        drop(dead);
        let store = RecoveryStore::new(&dir);
        let recovered = store.recover().unwrap().recovered;
        assert_eq!(recovered.len(), 1);

        fs::remove_dir_all(&dir).unwrap();
        let other = store.slot();
        assert!(other.capture(&edited("other")).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["crashed", "other"]);

        drop((store, recovered, other));
        let mut found = texts(&dir);
        found.sort();
        assert_eq!(found, ["crashed", "other"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_tern_that_recovered_and_never_wrote_keeps_what_it_took() {
        let dir = folder("recovered-unwritten");
        let dead = RecoveryStore::new(&dir);
        assert!(
            dead.slot()
                .capture(&edited("crashed"))
                .unwrap()
                .write()
                .unwrap()
        );
        let dead_lock = lock_file(&dir, &dead.session.id);
        drop(dead);
        assert!(dead_lock.exists());

        let first = RecoveryStore::new(&dir);
        let taken = first.recover().unwrap().recovered;
        assert_eq!(taken.len(), 1);
        assert!(!dead_lock.exists(), "the dead Tern's lock is swept");
        assert!(
            RecoveryStore::new(&dir)
                .recover()
                .unwrap()
                .recovered
                .is_empty(),
            "the first Tern is still running"
        );

        drop((first, taken));
        assert_eq!(texts(&dir), ["crashed"], "recovered once it is gone");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_untitled_document_emptied_leaves_nothing_to_recover() {
        let dir = folder("emptied");
        let slot = RecoveryStore::new(&dir).slot();
        let mut document = edited("draft");
        assert!(slot.capture(&document).unwrap().write().unwrap());

        document.select_all();
        document.backspace();
        assert!(document.is_dirty());
        slot.capture(&document).unwrap().write().unwrap();
        assert!(snapshot_texts(&dir).is_empty());

        document.insert("again");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["again"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_emptied_file_keeps_its_snapshot_since_saving_would_empty_the_file() {
        let dir = folder("emptied-file");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.md");
        fs::write(&file, "on disk").unwrap();
        let recovery = dir.join("recovery");
        let slot = RecoveryStore::new(&recovery).slot();
        let mut document = Document::open(&file).unwrap();
        document.select_all();
        document.backspace();
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&recovery), [""]);
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn the_folder_and_its_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = folder("private");
        let dir = root.join("Tern").join("Recovery");
        let slot = RecoveryStore::new(&dir).slot();
        assert!(slot.capture(&edited("secret")).unwrap().write().unwrap());

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        let files: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 2, "a snapshot and the session lock");
        for file in files {
            assert_eq!(mode(&file), 0o600, "{file:?}");
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_write_at_the_floor_after_a_deleted_folder_brings_every_snapshot_back() {
        let dir = folder("deleted-floor");
        let store = RecoveryStore::new(&dir);
        let (one, two) = (store.slot(), store.slot());
        let (first, second) = (edited("window one"), edited("window two"));
        assert!(one.capture(&first).unwrap().write().unwrap());
        assert!(two.capture(&second).unwrap().write().unwrap());

        // Nothing edited since, as at a quit right after the folder went.
        fs::remove_dir_all(&dir).unwrap();
        assert!(!one.capture(&first).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["window one", "window two"]);

        drop((store, one, two));
        let mut recovered = texts(&dir);
        recovered.sort();
        assert_eq!(recovered, ["window one", "window two"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_write_at_the_floor_in_a_session_that_never_wrote_makes_no_folder() {
        let dir = folder("floor-unwritten");
        let slot = RecoveryStore::new(&dir).slot();
        let document = edited("draft");
        slot.discard(document.version()).unwrap();
        assert!(!slot.capture(&document).unwrap().write().unwrap());
        assert!(!dir.exists());
    }

    #[test]
    fn a_discarded_snapshot_stays_gone_after_a_deleted_folder() {
        let dir = folder("deleted-discarded");
        let store = RecoveryStore::new(&dir);
        let saved = store.slot();
        let document = edited("saved text");
        assert!(saved.capture(&document).unwrap().write().unwrap());
        saved.discard(document.version()).unwrap();

        fs::remove_dir_all(&dir).unwrap();
        let other = store.slot();
        assert!(other.capture(&edited("other")).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["other"]);
        fs::remove_dir_all(dir).ok();
    }

    /// A slot with `v1` written, then the folder deleted and locked again,
    /// and a rewrite of `v1` staged but not yet committed.
    fn a_rewrite_of_v1_staged(
        test: &str,
    ) -> (
        PathBuf,
        RecoveryStore,
        RecoverySlot,
        Document,
        Body,
        PathBuf,
    ) {
        let dir = folder(test);
        let store = RecoveryStore::new(&dir);
        let slot = store.slot();
        let mut document = edited("v1");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        let v1 = Body::of(&document);

        fs::remove_dir_all(&dir).unwrap();
        store.session.claim().unwrap();
        let temp = slot.stage(&v1).unwrap();
        document.insert(" v2");
        (dir, store, slot, document, v1, temp)
    }

    #[test]
    fn a_rewrite_staged_before_a_newer_write_does_not_replace_it() {
        let (dir, store, slot, document, v1, temp) = a_rewrite_of_v1_staged("rewrite-vs-write");
        assert!(slot.capture(&document).unwrap().write().unwrap());

        let generation = store.session.generation.load(Ordering::Acquire);
        assert!(!slot.commit(v1, temp, Some(generation)).unwrap());
        assert_eq!(snapshot_texts(&dir), ["v1 v2"]);
        assert!(!names(&dir).iter().any(|name| name.ends_with(TEMP_SUFFIX)));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_rewrite_staged_before_a_discard_does_not_bring_the_text_back() {
        let (dir, store, slot, document, v1, temp) = a_rewrite_of_v1_staged("rewrite-vs-discard");
        slot.discard(document.version()).unwrap();

        let generation = store.session.generation.load(Ordering::Acquire);
        assert!(!slot.commit(v1, temp, Some(generation)).unwrap());
        assert!(names(&dir).is_empty(), "no snapshot and no temp left");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_rewrite_of_an_older_body_does_not_replace_the_snapshot_it_lost() {
        let dir = folder("rewrite-older-body");
        let store = RecoveryStore::new(&dir);
        let slot = store.slot();
        let mut document = edited("v1");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        let v1 = Body::of(&document);
        document.insert(" v2");
        assert!(slot.capture(&document).unwrap().write().unwrap());

        fs::remove_dir_all(&dir).unwrap();
        store.session.claim().unwrap();
        let temp = slot.stage(&v1).unwrap();
        let generation = store.session.generation.load(Ordering::Acquire);
        assert!(!slot.commit(v1, temp, Some(generation)).unwrap());
        store.session.restore().unwrap();
        assert_eq!(snapshot_texts(&dir), ["v1 v2"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_snapshot_that_cannot_be_moved_is_skipped_and_the_rest_still_come_back() {
        let dir = folder("unmovable");
        let dead = RecoveryStore::new(&dir);
        for text in ["first", "second"] {
            assert!(dead.slot().capture(&edited(text)).unwrap().write().unwrap());
        }
        drop(dead);
        let left = names(&dir);

        let store = RecoveryStore::new(&dir);
        // The second snapshot's new name is taken by a folder, so its rename fails.
        fs::create_dir(dir.join(format!("{}.1{SUFFIX}", store.session.id))).unwrap();
        let scan = store.recover().unwrap();
        let recovered: Vec<String> = scan.recovered.iter().map(|r| r.document.text()).collect();
        assert_eq!(recovered, ["first"]);
        assert_eq!(scan.skipped, 1);
        assert!(
            dir.join(&left[1]).exists(),
            "the second stays for the next launch"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_snapshot_that_cannot_be_locked_now_stays_for_a_later_recover() {
        let dir = folder("unlockable");
        let dead = RecoveryStore::new(&dir);
        assert!(
            dead.slot()
                .capture(&edited("draft"))
                .unwrap()
                .write()
                .unwrap()
        );
        drop(dead);
        let left = names(&dir);

        let store = RecoveryStore::new(&dir);
        // A folder where the session stages its lock, so locking fails.
        let staged = dir.join(format!(".{}{STAGED_LOCK_SUFFIX}", store.session.id));
        fs::create_dir(&staged).unwrap();
        let scan = store.recover().unwrap();
        assert!(scan.recovered.is_empty());
        assert_eq!(scan.skipped, 1);
        assert!(dir.join(&left[0]).exists(), "it keeps its old name");

        fs::remove_dir(&staged).unwrap();
        let scan = store.recover().unwrap();
        let recovered: Vec<String> = scan.recovered.iter().map(|r| r.document.text()).collect();
        assert_eq!(recovered, ["draft"]);
        assert_eq!(scan.skipped, 0);
        fs::remove_dir_all(dir).ok();
    }

    /// Two crashed Terns' snapshots of one unchanged doc.md, "older on disk"
    /// and "newer on disk": the folder, doc.md, the recovery folder, and the
    /// snapshots' names, older first.
    fn two_snapshots_of_one_file(test: &str) -> (PathBuf, PathBuf, PathBuf, [String; 2]) {
        let dir = folder(test);
        let file = dir.join("doc.md");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, "on disk").unwrap();
        let recovery = dir.join("recovery");
        let now = SystemTime::now();
        let names = [("older ", 60), ("newer ", 30)].map(|(edit, age)| {
            let mut document = Document::open(&file).unwrap();
            document.insert(edit);
            let slot = RecoveryStore::new(&recovery).slot();
            assert!(slot.capture(&document).unwrap().write().unwrap());
            File::options()
                .write(true)
                .open(slot.file())
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age))
                .unwrap();
            slot.file()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        });
        (dir, file, recovery, names)
    }

    fn shown(scan: &RecoveryScan) -> Vec<(Option<&Path>, String, Option<CopyReason>)> {
        scan.recovered
            .iter()
            .map(|r| (r.document.path(), r.document.text(), r.copy))
            .collect()
    }

    #[test]
    fn a_newer_snapshot_left_on_disk_does_not_unbind_the_older_one() {
        let (dir, file, recovery, _) = two_snapshots_of_one_file("newer-skipped");
        let store = RecoveryStore::new(&recovery);
        // The newer snapshot's new name is taken by a folder, so it stays.
        fs::create_dir(recovery.join(format!("{}.1{SUFFIX}", store.session.id))).unwrap();
        let scan = store.recover().unwrap();
        assert_eq!(
            shown(&scan),
            [(Some(file.as_path()), "older on disk".to_owned(), None)]
        );
        assert_eq!(scan.skipped, 1);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn two_terns_launching_at_once_bind_one_window_to_the_file() {
        let (dir, file, recovery, [older, newer]) = two_snapshots_of_one_file("two-launches");
        let first = RecoveryStore::new(&recovery);
        let second = RecoveryStore::new(&recovery);

        // The first lists and reads both snapshots. Before it moves either,
        // the second takes the newer one, as if it listed once the first had
        // moved the older one. The first then finds the newer one gone.
        let second_scan = std::cell::RefCell::new(None);
        let listing = [older.clone(), newer.clone()].into_iter().chain(
            std::iter::once_with(|| {
                *second_scan.borrow_mut() =
                    Some(second.recover_from([newer.clone()].map(Ok)).unwrap());
                None
            })
            .flatten(),
        );
        let first_scan = first.recover_from(listing.map(Ok)).unwrap();
        let second_scan = second_scan.into_inner().unwrap();

        assert_eq!(
            shown(&first_scan),
            [(
                None,
                "older on disk".to_owned(),
                Some(CopyReason::NewerSnapshot)
            )]
        );
        assert_eq!(
            shown(&second_scan),
            [(Some(file.as_path()), "newer on disk".to_owned(), None)]
        );
        assert_eq!(first_scan.skipped, 0, "the newer one was taken, not left");
        assert_eq!(second_scan.skipped, 0);

        // A third that listed both before they were taken finds them gone.
        let third = RecoveryStore::new(&recovery)
            .recover_from([older, newer].map(Ok))
            .unwrap();
        assert!(third.recovered.is_empty());
        assert_eq!(third.skipped, 0);
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn two_launches_checking_one_crashed_session_at_once_bind_one_window_to_the_file() {
        use std::os::fd::AsRawFd as _;
        let (dir, file, recovery, [older, newer]) = two_snapshots_of_one_file("probe-race");
        let newer_session = session_of(&newer).to_owned();
        assert_ne!(session_of(&older), newer_session, "two crashed sessions");
        let first = RecoveryStore::new(&recovery);
        let second = RecoveryStore::new(&recovery);

        // While the first lists the folder, the second checks whether the
        // newer snapshot's session is running. It holds that session's lock
        // for the check, as `liveness` does, exactly when the first checks it.
        let probe = std::cell::RefCell::new(None::<File>);
        let lock_path = lock_file(&recovery, &newer_session);
        let listing = [older.clone()]
            .into_iter()
            .chain(
                std::iter::once_with(|| {
                    let held = File::open(&lock_path).unwrap();
                    // SAFETY: `flock` only uses the descriptor, which `held`
                    // keeps open.
                    let locked =
                        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
                    assert_eq!(locked, 0);
                    *probe.borrow_mut() = Some(held);
                    None
                })
                .flatten(),
            )
            .chain([newer.clone()])
            .chain(
                std::iter::once_with(|| {
                    probe.borrow_mut().take();
                    None
                })
                .flatten(),
            );
        let first_scan = first.recover_from(listing.map(Ok)).unwrap();
        let second_scan = second.recover().unwrap();

        assert_eq!(
            shown(&first_scan),
            [
                (
                    None,
                    "older on disk".to_owned(),
                    Some(CopyReason::NewerSnapshot)
                ),
                (Some(file.as_path()), "newer on disk".to_owned(), None),
            ]
        );
        assert!(second_scan.recovered.is_empty());
        assert_eq!(first_scan.skipped, 0);
        assert_eq!(second_scan.skipped, 0);
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_that_cannot_be_read_is_skipped_and_stays_for_a_later_launch() {
        use std::os::unix::fs::PermissionsExt;

        let dir = folder("unreadable");
        let dead = RecoveryStore::new(&dir);
        for text in ["first", "second"] {
            assert!(dead.slot().capture(&edited(text)).unwrap().write().unwrap());
        }
        drop(dead);
        let unreadable = dir.join(&names(&dir)[1]);
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();

        let scan = RecoveryStore::new(&dir).recover().unwrap();
        let recovered: Vec<String> = scan.recovered.iter().map(|r| r.document.text()).collect();
        assert_eq!(recovered, ["first"]);
        assert_eq!(scan.skipped, 1);

        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(texts(&dir), ["second"], "a later launch gets it");
        fs::remove_dir_all(dir).ok();
    }

    /// Two windows written, then the folder deleted and made again with a
    /// folder at `blocked`'s snapshot path, so writing that snapshot fails.
    fn two_windows_after_a_deleted_folder(
        test: &str,
        blocked: usize,
    ) -> (PathBuf, RecoveryStore, [RecoverySlot; 2], Document) {
        let dir = folder(test);
        let store = RecoveryStore::new(&dir);
        let slots = [store.slot(), store.slot()];
        let first = edited("window one");
        assert!(slots[0].capture(&first).unwrap().write().unwrap());
        assert!(
            slots[1]
                .capture(&edited("window two"))
                .unwrap()
                .write()
                .unwrap()
        );
        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir_all(slots[blocked].file()).unwrap();
        (dir, store, slots, first)
    }

    #[test]
    fn a_snapshot_that_failed_to_come_back_is_written_at_the_next_write() {
        let (dir, store, [one, two], mut first) =
            two_windows_after_a_deleted_folder("restore-retry", 1);
        first.insert(" more");
        assert!(one.capture(&first).unwrap().write().is_err());
        assert_eq!(snapshot_texts(&dir), ["window one more"]);

        fs::remove_dir(two.file()).unwrap();
        assert!(!one.capture(&first).unwrap().write().unwrap());
        assert_eq!(snapshot_texts(&dir), ["window one more", "window two"]);
        drop((store, one, two));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_window_whose_own_write_fails_still_brings_the_others_back() {
        let (dir, store, [one, two], mut first) =
            two_windows_after_a_deleted_folder("own-write-fails", 0);
        first.insert(" more");
        assert!(one.capture(&first).unwrap().write().is_err());
        assert_eq!(snapshot_texts(&dir), ["window two"]);
        drop((store, one, two));
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_session_whose_lock_cannot_be_opened_is_left_alone_and_counted() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("unopenable-lock");
        let first = RecoveryStore::new(&dir);
        let slots = [first.slot(), first.slot(), first.slot()];
        for (slot, text) in slots.iter().zip(["one", "two", "three"]) {
            assert!(slot.capture(&edited(text)).unwrap().write().unwrap());
        }
        let temp = dir.join(format!(".{}.ff{TEMP_SUFFIX}", first.session.id));
        fs::write(&temp, "half written").unwrap();
        let lock = lock_file(&dir, &first.session.id);
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o000)).unwrap();

        let scan = RecoveryStore::new(&dir).recover().unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(scan.recovered.is_empty());
        assert_eq!(scan.skipped, 3, "the user hears about each one");
        assert!(lock.exists());
        assert!(temp.exists(), "its Tern may still be writing it");
        assert_eq!(snapshot_texts(&dir), ["one", "three", "two"]);
        drop((first, slots));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_listing_that_fails_partway_is_reported_and_keeps_the_rest_for_later() {
        let dir = folder("listing-fails");
        let crashed = RecoveryStore::new(&dir);
        for text in ["seen", "unseen"] {
            assert!(
                crashed
                    .slot()
                    .capture(&edited(text))
                    .unwrap()
                    .write()
                    .unwrap()
            );
        }
        drop(crashed);
        let [seen, unseen] = <[String; 2]>::try_from(names(&dir)).unwrap();

        // As std's `ReadDir` does, the listing ends after its error.
        let listing = [Ok(seen), Err(io::Error::other("listing failed"))];
        let scan = RecoveryStore::new(&dir).recover_from(listing).unwrap();
        assert!(scan.incomplete, "the user hears about it");
        assert_eq!(scan.skipped, 0, "how many it missed is unknown");
        assert_eq!(shown(&scan), [(None, "seen".to_owned(), None)]);
        assert_eq!(snapshot_texts(&dir), ["seen", "unseen"]);
        assert!(names(&dir).contains(&unseen), "left for a later launch");

        let later = RecoveryStore::new(&dir).recover().unwrap();
        assert!(!later.incomplete);
        assert_eq!(shown(&later), [(None, "unseen".to_owned(), None)]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_session_is_named_after_its_process() {
        let store = RecoveryStore::new(folder("process-id"));
        let pid = format!("{:x}", std::process::id());
        assert!(
            store.session.id.split('-').any(|part| part == pid),
            "{} names process {pid}, so Terns started at once in other processes don't share it",
            store.session.id
        );
    }

    #[test]
    fn launches_that_reuse_a_process_id_never_share_a_session() {
        assert_ne!(session_id(1_000, 42, 0), session_id(2_000, 42, 0));
    }

    #[test]
    fn a_session_is_named_after_the_time_it_started() {
        let id = RecoveryStore::new(folder("start-time")).session.id.clone();
        let started = u128::from_str_radix(id.split('-').next().unwrap(), 16).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        assert!(
            now.abs_diff(started) < 60_000_000_000,
            "{id} names its start time"
        );
    }

    #[test]
    fn stores_made_in_one_process_never_share_a_session() {
        let dir = folder("same-process");
        let ids: HashSet<String> = (0..10_000)
            .map(|_| RecoveryStore::new(&dir).session.id.clone())
            .collect();
        assert_eq!(ids.len(), 10_000);
    }
}
