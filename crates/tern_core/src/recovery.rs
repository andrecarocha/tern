//! Snapshots of unsaved documents in a private folder, so a crash or a forced
//! quit doesn't lose them.
//!
//! Every snapshot write and removal for one document is ordered by that
//! document's floor: the highest version written or discarded. A write lands
//! only above the floor, so late, duplicate and reordered background writes
//! can never bring back text the user saved or chose not to keep.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use ropey::Rope;

use crate::Document;

const MAGIC: &[u8] = b"tern-recovery 1\n";
const SUFFIX: &str = ".tern-recovery";
const TEMP_SUFFIX: &str = ".tern-recovery.tmp";

static NONCE: AtomicU64 = AtomicU64::new(0);

/// Every file it writes is `dir.join(<generated name>)`; the user's path is
/// only data inside a file.
pub struct RecoveryStore {
    dir: Arc<Path>,
    session: String,
    next: AtomicU64,
}

impl RecoveryStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        Self {
            dir: dir.into().into(),
            session: format!("{nanos:x}-{:x}", std::process::id()),
            next: AtomicU64::new(0),
        }
    }

    /// A slot with a fresh snapshot file, unique across processes and launches.
    pub fn slot(&self) -> RecoverySlot {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        RecoverySlot::new(self.dir.clone(), format!("{}-{n:x}", self.session), 0)
    }

    /// Every valid snapshot as a dirty document bound to its original path (or
    /// Untitled), oldest first. Each keeps its file through `slot`, so a second
    /// crash before the next edit still has it. Invalid files are skipped and
    /// left on disk, since a newer Tern may own them. Leftover temp files are
    /// deleted. Never opens the user's files.
    pub fn recover(&self) -> io::Result<Vec<Recovered>> {
        let entries = match fs::read_dir(&self.dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                if name.ends_with(TEMP_SUFFIX) {
                    fs::remove_file(entry.path()).ok();
                }
                continue;
            }
            let Some(id) = name.strip_suffix(SUFFIX) else {
                continue;
            };
            let Some((path, text)) = fs::read(entry.path()).ok().and_then(|bytes| decode(&bytes))
            else {
                continue;
            };
            let modified = entry.metadata().and_then(|meta| meta.modified()).ok();
            found.push((modified, id.to_owned(), path, text));
        }
        found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        Ok(found
            .into_iter()
            .map(|(_, id, path, text)| {
                let document = Document::recovered(path, &text);
                let slot = RecoverySlot::new(self.dir.clone(), id, document.version());
                Recovered { document, slot }
            })
            .collect())
    }
}

/// One document's snapshot file plus the floor that orders every write and
/// removal for it.
#[derive(Clone, Debug)]
pub struct RecoverySlot {
    dir: Arc<Path>,
    id: Arc<str>,
    floor: Arc<Mutex<u64>>,
}

impl RecoverySlot {
    fn new(dir: Arc<Path>, id: String, floor: u64) -> Self {
        Self {
            dir,
            id: id.into(),
            floor: Arc::new(Mutex::new(floor)),
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join(format!("{}{SUFFIX}", self.id))
    }

    /// The floor only ever holds a plain number, so a panic elsewhere while it
    /// was locked cannot leave it inconsistent.
    fn floor(&self) -> MutexGuard<'_, u64> {
        self.floor.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The document's unsaved state, or `None` when it is clean. O(1), with no
    /// I/O and no lock, so it is safe on the main thread.
    pub fn capture(&self, document: &Document) -> Option<Draft> {
        document.is_dirty().then(|| Draft {
            slot: self.clone(),
            version: document.version(),
            path: document.path().map(Path::to_path_buf),
            text: document.buffer().rope().clone(),
        })
    }

    /// Changes up to `through_version` need no recovery. Removes the snapshot
    /// unless a newer one is already committed, and rejects every later write
    /// at or below that version. Idempotent.
    pub fn discard(&self, through_version: u64) -> io::Result<()> {
        let mut floor = self.floor();
        if *floor > through_version {
            return Ok(());
        }
        *floor = through_version;
        match fs::remove_file(self.file()) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    }
}

/// A document's text at one version, writable from any thread.
pub struct Draft {
    slot: RecoverySlot,
    version: u64,
    path: Option<PathBuf>,
    text: Rope,
}

impl Draft {
    /// Make this draft the snapshot on disk, atomically. Returns `Ok(false)`,
    /// writing nothing, when a write or discard at or above its version already
    /// happened. Blocking I/O, including an fsync.
    pub fn write(self) -> io::Result<bool> {
        if self.version <= *self.slot.floor() {
            return Ok(false);
        }
        let temp = self.stage()?;
        self.commit(temp)
    }

    /// Write a complete, synced temp file next to the snapshot. Holds no lock,
    /// so the main thread never waits on this fsync.
    fn stage(&self) -> io::Result<PathBuf> {
        fs::create_dir_all(&self.slot.dir)?;
        let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            ".{}.{:x}-{nonce:x}{TEMP_SUFFIX}",
            self.slot.id,
            std::process::id()
        );
        let temp = self.slot.dir.join(name);
        let written = self.encode_to(&temp);
        if written.is_err() {
            fs::remove_file(&temp).ok();
        }
        written.map(|()| temp)
    }

    /// Rename under the same lock `discard` holds while it unlinks, so the two
    /// can never interleave.
    fn commit(self, temp: PathBuf) -> io::Result<bool> {
        let mut floor = self.slot.floor();
        let committed = if self.version <= *floor {
            Ok(false)
        } else {
            fs::rename(&temp, self.slot.file()).map(|()| {
                *floor = self.version;
                true
            })
        };
        drop(floor);
        if !matches!(committed, Ok(true)) {
            fs::remove_file(&temp).ok();
        }
        committed
    }

    fn encode_to(&self, temp: &Path) -> io::Result<()> {
        // A path that can't be stored exactly is dropped, never bound wrong.
        let path = self
            .path
            .as_deref()
            .and_then(|path| std::path::absolute(path).ok());
        let path = path.as_deref().and_then(Path::to_str).unwrap_or_default();
        let mut file = io::BufWriter::new(fs::File::create(temp)?);
        file.write_all(MAGIC)?;
        writeln!(file, "{} {}", path.len(), self.text.len_bytes())?;
        file.write_all(path.as_bytes())?;
        for chunk in self.text.chunks() {
            file.write_all(chunk.as_bytes())?;
        }
        file.into_inner()?.sync_all()
    }
}

/// A snapshot found at launch: a dirty document and the slot that owns its file.
pub struct Recovered {
    pub document: Document,
    pub slot: RecoverySlot,
}

/// `MAGIC`, then "<path_len> <text_len>\n" in decimal bytes, then the path
/// (empty for Untitled) and the text. Length prefixes need no escaping, since
/// macOS file names can hold newlines, and the exact total length rejects a
/// torn or padded file.
fn decode(bytes: &[u8]) -> Option<(Option<PathBuf>, String)> {
    let rest = bytes.strip_prefix(MAGIC)?;
    let newline = rest.iter().position(|&byte| byte == b'\n')?;
    let (path_len, text_len) = std::str::from_utf8(&rest[..newline])
        .ok()?
        .split_once(' ')?;
    let path_len: usize = path_len.parse().ok()?;
    let text_len: usize = text_len.parse().ok()?;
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
    Some((path, std::str::from_utf8(text).ok()?.to_owned()))
}

#[cfg(test)]
mod tests {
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

    /// The text of every snapshot file in `dir`, whoever owns it: what a
    /// crash of every Tern would leave.
    fn on_disk(dir: &Path) -> Vec<String> {
        let mut texts: Vec<String> = names(dir)
            .into_iter()
            .filter(|name| name.ends_with(SUFFIX) && !name.starts_with('.'))
            .filter_map(|name| decode(&fs::read(dir.join(name)).ok()?))
            .map(|(_, text)| text)
            .collect();
        texts.sort();
        texts
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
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
        assert!(RecoveryStore::new(&dir).recover().unwrap().is_empty());
        assert!(!dir.exists(), "recover creates nothing");
    }

    #[test]
    fn discard_removes_the_snapshot_and_a_missing_one_is_fine() {
        let dir = folder("discard");
        let slot = RecoveryStore::new(&dir).slot();
        let document = edited("draft");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(texts(&dir), ["draft"]);

        slot.discard(document.version()).unwrap();
        assert!(texts(&dir).is_empty());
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
        assert_eq!(texts(&dir), ["ab"]);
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
        assert!(texts(&dir).is_empty());

        let written = slot.capture(&document).unwrap();
        let duplicate = slot.capture(&document).unwrap();
        assert!(!written.write().unwrap(), "same version as the discard");
        assert!(!duplicate.write().unwrap());
        assert!(texts(&dir).is_empty());

        document.insert("b");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        slot.discard(document.version()).unwrap();
        assert!(
            texts(&dir).is_empty(),
            "write, then a discard at its version"
        );

        document.insert("c");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(texts(&dir), ["abc"], "a newer edit is written again");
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
        assert_eq!(texts(&dir), ["ab"]);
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
            assert_eq!(texts(&dir), [document.text()], "round {round}");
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
        bad_magic[14] = b'2';
        let bad: [(&str, Vec<u8>); 6] = [
            ("truncated", valid[..valid.len() - 1].to_vec()),
            ("padded", padded),
            ("bad-magic", bad_magic),
            ("bad-counts", b"tern-recovery 1\n0 x\nabc".to_vec()),
            ("not-utf8", b"tern-recovery 1\n0 3\nca\xe9".to_vec()),
            ("relative", b"tern-recovery 1\n8 4\nnotes.mdtext".to_vec()),
        ];
        for (name, bytes) in &bad {
            fs::write(dir.join(format!("{name}{SUFFIX}")), bytes).unwrap();
        }
        fs::write(dir.join(format!(".old.1-2{TEMP_SUFFIX}")), &valid).unwrap();
        fs::write(dir.join("notes.txt"), &valid).unwrap();
        fs::write(dir.join("valid-text"), &valid).unwrap();
        let before = names(&dir);

        assert_eq!(texts(&dir), ["valid"]);
        let after = names(&dir);
        let swept: Vec<_> = before.iter().filter(|name| !after.contains(name)).collect();
        assert_eq!(swept, [&format!(".old.1-2{TEMP_SUFFIX}")]);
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
        let document = Document::recovered(Some(PathBuf::from("notes/today.md")), "text");
        let store = RecoveryStore::new(&dir);
        assert!(store.slot().capture(&document).unwrap().write().unwrap());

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

        let mut first = RecoveryStore::new(&dir).recover().unwrap();
        assert_eq!(first.len(), 1);
        let Recovered { mut document, slot } = first.remove(0);
        assert!(
            !slot.capture(&document).unwrap().write().unwrap(),
            "an unedited recovered document is already on disk"
        );
        assert_eq!(texts(&dir), ["draft"], "a second crash still has it");

        document.insert("more ");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(texts(&dir), ["more draft"]);

        slot.discard(document.version()).unwrap();
        assert!(texts(&dir).is_empty());
        fs::remove_dir_all(dir).ok();
    }

    /// (title, path, text) of what the next launch restores.
    fn reopened(dir: &Path) -> Vec<(String, Option<PathBuf>, String)> {
        let mut found: Vec<_> = RecoveryStore::new(dir)
            .recover()
            .unwrap()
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
        let Recovered { mut document, slot } = store.recover().unwrap().remove(0);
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
    fn a_second_running_tern_leaves_the_first_ones_snapshots_and_temps_alone() {
        let dir = folder("live");
        let first = RecoveryStore::new(&dir);
        let slot = first.slot();
        let mut document = edited("draft");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        document.insert("more ");
        let in_flight = slot.capture(&document).unwrap();
        let temp = in_flight.stage().unwrap();

        assert!(
            RecoveryStore::new(&dir).recover().unwrap().is_empty(),
            "the first Tern is still running"
        );
        assert!(in_flight.commit(temp).unwrap(), "its staged write lands");
        assert_eq!(on_disk(&dir), ["more draft"]);

        drop((first, slot));
        assert_eq!(texts(&dir), ["more draft"], "recovered once it is gone");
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
        assert!(on_disk(&dir).is_empty());

        document.insert("again");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        assert_eq!(on_disk(&dir), ["again"]);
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
        assert_eq!(on_disk(&recovery), [""]);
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
        let files = names(&dir);
        assert!(!files.is_empty());
        for name in files {
            assert_eq!(mode(&dir.join(&name)), 0o600, "{name}");
        }
        fs::remove_dir_all(root).ok();
    }
}
