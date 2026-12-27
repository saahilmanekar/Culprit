mod gaps;
mod limits;
mod summaries;

pub use gaps::MOST_GAPS;
pub use summaries::{MOST_MINUTES, MOST_WINDOWS, SavedKind, SavedWorkload};

use crate::groups::AppId;
use limits::Limits;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, FileType, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// "CULP". Marks a database as ours. Never change it.
const MARK: i32 = 0x4355_4C50;

/// Goes up whenever the layout of the database changes.
const FORMAT: i32 = 2;

/// Every SQLite database starts with this.
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";
/// Where the header has the mark, as a big-endian number.
const MARK_AT: usize = 68;

/// How long to wait for another program that's using the database, before it's an error.
const LONGEST_WAIT: Duration = Duration::from_secs(1);

/// The database file on disk, where finished summaries are kept.
///
/// SQLite keeps two more files next to it. New data goes to the one ending in `-wal` first, and
/// `-shm` helps to find it there.
#[derive(Debug)]
pub struct Store {
    db: Connection,
    path: PathBuf,
    limits: Limits,
    /// The numbers of apps without a bundle ID. Their paths aren't saved, so this is the only
    /// thing that tells two with the same name apart.
    app_folders: HashMap<AppId, i64>,
}

/// What went wrong with the database. If it couldn't be opened, files that were already there are
/// left as they were.
#[derive(Debug)]
pub enum StoreError {
    /// A symbolic link, or a folder instead of a file, or the other way around.
    WrongType(PathBuf),
    WrongOwner(PathBuf),
    /// Its permissions let other users in.
    NotPrivate(PathBuf),
    /// One of SQLite's extra files that shouldn't be there. Opening the database could mix up
    /// their contents.
    Leftover(PathBuf),
    /// Not made by Culprit, or not a database at all.
    NotOurs,
    /// Made by another version of Culprit, with a layout we don't know.
    UnknownFormat(i32),
    Damaged(String),
    /// Something in a summary can't be stored as it is.
    NotSavable(&'static str),
    /// Not newer than what's already saved, so it could push out something newer.
    Stale,
    /// Too much is waiting in SQLite's extra files, probably because another program keeps
    /// reading. Saving works again once it stops.
    Full,
    Sqlite(rusqlite::Error),
    Io(io::Error),
}

/// What to tell the user. Never has a path in it, because those contain the user's name. The
/// errors from SQLite and macOS can have one too, so only their kind is shown.
impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::WrongType(_) => write!(f, "the database or its folder is something else"),
            Self::WrongOwner(_) => write!(f, "the database or its folder isn't yours"),
            Self::NotPrivate(_) => write!(f, "other users can open the database or its folder"),
            Self::Leftover(_) => write!(f, "there are old SQLite files next to the database"),
            Self::NotOurs => write!(f, "the database wasn't made by Culprit"),
            Self::UnknownFormat(format) => {
                write!(
                    f,
                    "another version of Culprit made the database (format {format})"
                )
            }
            Self::Damaged(_) => write!(f, "the database is damaged"),
            Self::NotSavable(what) => write!(f, "something can't be stored: {what}"),
            Self::Stale => write!(f, "the database already has something newer"),
            Self::Full => write!(f, "another program is holding up the database"),
            Self::Sqlite(error) => match error.sqlite_error_code() {
                Some(code) => write!(f, "SQLite reported {code:?}"),
                None => write!(f, "SQLite reported an error"),
            },
            Self::Io(error) => write!(f, "macOS reported: {}", error.kind()),
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                Self::Damaged(error.to_string())
            }
            _ => Self::Sqlite(error),
        }
    }
}

impl Store {
    /// Opens the database, or creates it if there isn't one. The folder is created too, but not
    /// the folders above it.
    ///
    /// Everything has to belong to `user_id` and be closed to other users. Access lists (ACLs)
    /// aren't checked. An existing database is checked completely before anything can write to
    /// it, which takes longer the bigger it is.
    ///
    /// Only one program at a time may do this, so the daemon has to take its lock first.
    pub fn open(path: &Path, user_id: u32) -> Result<Self, StoreError> {
        Self::open_with(path, user_id, Limits::REAL)
    }

    fn open_with(path: &Path, user_id: u32, limits: Limits) -> Result<Self, StoreError> {
        let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        };
        prepare_folder(folder, user_id)?;

        // Links above our own folder are fine, but SQLite is told to refuse any.
        let path = folder.canonicalize()?.join(name);
        if !exists(&path)? {
            create(&path, limits)?;
        }
        check(&path, user_id)?;
        Ok(Self {
            db: connect(&path, limits)?,
            path,
            limits,
            app_folders: HashMap::new(),
        })
    }

    /// Whether each save waits until it's really on the disk. That makes it much slower, but it
    /// should then survive a forced restart or a power failure. Without it, macOS decides when
    /// that happens, so the last saves can be lost.
    pub fn force_writes(&mut self, on: bool) -> Result<(), StoreError> {
        // The kind of wait goes first, so a save never waits in a way that proves nothing.
        self.db.pragma_update(None, "fullfsync", on)?;
        let synchronous = if on { "full" } else { "normal" };
        self.db.pragma_update(None, "synchronous", synchronous)?;
        Ok(())
    }

    /// Dropping it closes it too, but then nobody hears about errors.
    pub fn close(self) -> Result<(), StoreError> {
        self.db.close().map_err(|(_, error)| error.into())
    }
}

/// Makes the folder for the database if there isn't one, but not the folders above it. Either
/// way, it has to belong to `user_id` and be closed to other users.
pub fn prepare_folder(folder: &Path, user_id: u32) -> Result<(), StoreError> {
    match DirBuilder::new().mode(0o700).create(folder) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error.into()),
        _ => check_private(folder, FileType::is_dir, user_id),
    }
}

/// Makes the database under another name first. It only gets its real name once it's complete, so
/// an empty or half-written file under that name is never ours.
///
/// If this gets interrupted, the next try picks a new name. The tiny file that's left behind
/// stays, because we don't delete files without knowing what they are.
fn create(path: &Path, limits: Limits) -> Result<(), StoreError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let leftover = with_suffix(path, suffix);
        if exists(&leftover)? {
            return Err(StoreError::Leftover(leftover));
        }
    }

    let mut number = 0;
    let new = loop {
        let new = with_suffix(path, &format!(".new-{number}"));
        // SQLite would let other users read it. Its extra files copy these permissions.
        let created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new);
        match created {
            Ok(_) => break new,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error.into()),
        }
    };
    let db = connect(&new, limits)?;
    db.pragma_update(None, "application_id", MARK)?;
    db.pragma_update(None, "user_version", FORMAT)?;
    summaries::create_tables(&db)?;
    db.execute_batch(include_str!("store/gaps.sql"))?;
    db.close().map_err(|(_, error)| error)?;

    // Unlike a rename, this fails if the name has been taken in the meantime.
    fs::hard_link(&new, path)?;
    fs::remove_file(&new)?;
    Ok(())
}

/// Checks an existing database without changing it or SQLite's extra files.
///
/// There's one exception: if only `-shm` is missing, SQLite makes a new one.
fn check(path: &Path, user_id: u32) -> Result<(), StoreError> {
    let [wal, shm, journal] = ["-wal", "-shm", "-journal"].map(|suffix| with_suffix(path, suffix));
    check_private(path, FileType::is_file, user_id)?;
    for extra in [&wal, &shm] {
        if exists(extra)? {
            check_private(extra, FileType::is_file, user_id)?;
        }
    }
    // Only databases without a WAL have one, and SQLite would copy it into ours.
    if exists(&journal)? {
        return Err(StoreError::Leftover(journal));
    }
    if !has_our_mark(path)? {
        return Err(StoreError::NotOurs);
    }

    let how = if !exists(&wal)? || fs::metadata(&wal)?.len() == 0 {
        // Everything is in the main file, so SQLite doesn't need the others.
        "immutable=1"
    } else if exists(&shm)? {
        "mode=ro&readonly_shm=1"
    } else {
        "mode=ro"
    };
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = Connection::open_with_flags(uri(path, how), flags)?;

    let format = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if format != FORMAT {
        return Err(StoreError::UnknownFormat(format));
    }
    // Opening a database doesn't notice damage further in.
    let result: String = db.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if result != "ok" {
        return Err(StoreError::Damaged(result));
    }
    Ok(())
}

fn connect(path: &Path, limits: Limits) -> Result<Connection, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = Connection::open_with_flags(path, flags)?;
    db.busy_timeout(LONGEST_WAIT)?;

    // SQLite answers with the mode it really uses.
    let mode: String = db.pragma_update_and_check(None, "journal_mode", "wal", |row| row.get(0))?;
    if mode != "wal" {
        return Err(io::Error::other(format!("SQLite uses {mode} instead of a WAL")).into());
    }
    // A power failure can lose the last measurements we saved, in exchange for fewer waits for
    // the disk. The database itself should stay intact, because SQLite still waits before and
    // after it copies the WAL into the main file.
    db.pragma_update(None, "synchronous", "normal")?;
    // On macOS, only this kind of wait makes sure the data has reached the disk.
    db.pragma_update(None, "checkpoint_fullfsync", true)?;
    // In KiB. How big the page cache should get, not a limit on all the memory SQLite uses.
    db.pragma_update(None, "cache_size", -2000)?;
    // Otherwise SQLite can make more files, which wouldn't count towards the limits.
    db.pragma_update(None, "temp_store", "memory")?;
    limits::set_foreign_keys(&db, true)?;
    limits::limit_file(&db, limits.allocated)?;
    Ok(db)
}

/// Reads the file itself, so SQLite never touches a database that isn't ours.
fn has_our_mark(path: &Path) -> io::Result<bool> {
    let mut header = Vec::new();
    File::open(path)?.take(100).read_to_end(&mut header)?;
    let mark = header.get(MARK_AT..MARK_AT + 4);
    Ok(header.starts_with(SQLITE_HEADER) && mark == Some(&MARK.to_be_bytes()))
}

/// Looks at the file or folder itself, not at what a link points to.
fn check_private(
    path: &Path,
    right_type: fn(&FileType) -> bool,
    user_id: u32,
) -> Result<(), StoreError> {
    let found = fs::symlink_metadata(path)?;
    if !right_type(&found.file_type()) {
        return Err(StoreError::WrongType(path.to_path_buf()));
    }
    if found.uid() != user_id {
        return Err(StoreError::WrongOwner(path.to_path_buf()));
    }
    if found.mode() & 0o077 != 0 {
        return Err(StoreError::NotPrivate(path.to_path_buf()));
    }
    Ok(())
}

/// Also true for a link that leads nowhere.
fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

/// SQLite only takes some options as part of a URI, where `?`, `#` and `%` mean something.
fn uri(path: &Path, options: &str) -> String {
    let mut uri = "file:".to_string();
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._".contains(&byte) {
            uri.push(byte.into());
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri + "?" + options
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A folder that's deleted at the end of the test. The database is in another folder inside
    /// it, with a name that has to be escaped in a URI.
    pub(super) struct Place(PathBuf);

    impl Place {
        pub(super) fn new(test: &str) -> Self {
            let name = format!("culprit-store-{test}-{}", std::process::id());
            let root = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&root);
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn folder(&self) -> PathBuf {
            self.0.join("100% ours? #1")
        }

        pub(super) fn path(&self) -> PathBuf {
            self.folder().join("culprit.sqlite")
        }

        pub(super) fn extra(&self, suffix: &str) -> PathBuf {
            with_suffix(&self.path(), suffix)
        }

        fn user_id(&self) -> u32 {
            fs::metadata(&self.0).unwrap().uid()
        }

        pub(super) fn open(&self) -> Result<Store, StoreError> {
            Store::open(&self.path(), self.user_id())
        }

        pub(super) fn open_with(&self, limits: Limits) -> Store {
            Store::open_with(&self.path(), self.user_id(), limits).unwrap()
        }

        /// Puts a file there that only we can open, like the ones we make ourselves.
        fn write(&self, path: &Path, contents: &[u8]) {
            let _ = DirBuilder::new().mode(0o700).create(self.folder());
            fs::write(path, contents).unwrap();
            fs::set_permissions(path, PermissionsExt::from_mode(0o600)).unwrap();
        }

        /// Every file in the folder, with its permissions and contents.
        pub(super) fn files(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
            let files = fs::read_dir(self.folder()).unwrap().map(|file| {
                let path = file.unwrap().path();
                let mode = fs::symlink_metadata(&path).unwrap().mode() & 0o777;
                let contents = fs::read(&path).unwrap_or_default();
                (path, (mode, contents))
            });
            files.collect()
        }

        /// Tries to open it, and checks that nothing in the folder changed.
        fn refused(&self) -> StoreError {
            let before = self.files();
            let error = self.open().unwrap_err();
            assert!(self.files() == before, "{error:?} changed a file");
            error
        }

        /// Fills the database, and leaves it the way a crash would: with the last change only
        /// in the WAL.
        fn crash_after(&self, last_change: &str) {
            let test = self.0.file_name().unwrap().to_str().unwrap();
            let working = Place::new(&format!("crash-{test}"));
            let store = working.open().unwrap();
            fill(&store);
            store.db.execute_batch(last_change).unwrap();
            for suffix in ["", "-wal", "-shm"] {
                self.write(
                    &self.extra(suffix),
                    &fs::read(working.extra(suffix)).unwrap(),
                );
            }
            assert!(!self.files()[&self.extra("-wal")].1.is_empty());
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 200 KB, all of it in the main file.
    fn fill(store: &Store) {
        let fill = "CREATE TABLE numbers (n INTEGER, filler BLOB);
            WITH RECURSIVE count(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM count WHERE n < 1000)
            INSERT INTO numbers SELECT n, zeroblob(200) FROM count;
            PRAGMA wal_checkpoint(TRUNCATE);";
        store.db.execute_batch(fill).unwrap();
    }

    fn sum(store: &Store) -> i64 {
        let sum = "SELECT sum(n) FROM numbers";
        store.db.query_row(sum, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn keeps_data_after_closing() {
        let place = Place::new("reopen");
        let store = place.open().unwrap();
        fill(&store);
        store.close().unwrap();
        assert_eq!(sum(&place.open().unwrap()), 500_500);
    }

    #[test]
    fn only_forces_writes_while_told_to() {
        let place = Place::new("force");
        let mut store = place.open().unwrap();
        let settings = |store: &Store| {
            ["synchronous", "fullfsync", "checkpoint_fullfsync"]
                .map(|name| store.db.pragma_query_value(None, name, |row| row.get(0)))
                .map(Result::<i64, _>::unwrap)
        };
        // 1 is normal and 2 is full.
        assert_eq!(settings(&store), [1, 0, 1]);
        store.force_writes(true).unwrap();
        assert_eq!(settings(&store), [2, 1, 1]);
        store.force_writes(false).unwrap();
        assert_eq!(settings(&store), [1, 0, 1]);
    }

    #[test]
    fn keeps_what_only_reached_the_wal_before_a_crash() {
        for shm in ["kept", "missing", "empty", "nonsense"] {
            let place = Place::new(&format!("wal-{shm}"));
            place.crash_after("INSERT INTO numbers (n) VALUES (7)");
            match shm {
                "missing" => fs::remove_file(place.extra("-shm")).unwrap(),
                "empty" => place.write(&place.extra("-shm"), b""),
                "nonsense" => place.write(&place.extra("-shm"), &[0xA5; 32768]),
                _ => {}
            }
            assert_eq!(sum(&place.open().unwrap()), 500_507, "-shm {shm}");
        }
    }

    #[test]
    fn only_the_user_can_open_a_new_database() {
        let place = Place::new("private");
        let store = place.open().unwrap();
        fill(&store);
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(&place.folder()), 0o700);
        for suffix in ["", "-wal", "-shm"] {
            assert_eq!(mode(&place.extra(suffix)), 0o600, "{suffix}");
        }
    }

    #[test]
    fn refuses_files_other_users_could_open() {
        let place = Place::new("not-private");
        place.crash_after("INSERT INTO numbers (n) VALUES (7)");
        let folder = place.folder();
        let files = ["", "-wal", "-shm"].map(|suffix| place.extra(suffix));
        for path in files.iter().chain([&folder]) {
            let private = fs::metadata(path).unwrap().permissions();
            for others in [0o040, 0o004, 0o020, 0o002, 0o010, 0o001] {
                let open = PermissionsExt::from_mode(private.mode() | others);
                fs::set_permissions(path, open).unwrap();
                let error = place.refused();
                assert!(matches!(error, StoreError::NotPrivate(_)), "{error:?}");
            }
            fs::set_permissions(path, private).unwrap();
        }
        place.open().unwrap();
    }

    #[test]
    fn refuses_files_of_another_user() {
        let place = Place::new("owner");
        place.open().unwrap().close().unwrap();
        let before = place.files();
        let someone_else = place.user_id() + 1;
        let folder = Store::open(&place.path(), someone_else).unwrap_err();
        assert!(matches!(folder, StoreError::WrongOwner(path) if path == place.folder()));
        let file = check(&place.path(), someone_else).unwrap_err();
        assert!(matches!(file, StoreError::WrongOwner(path) if path == place.path()));
        assert!(place.files() == before);
    }

    #[test]
    fn refuses_links() {
        let place = Place::new("links");
        place.crash_after("INSERT INTO numbers (n) VALUES (7)");
        for suffix in ["", "-wal", "-shm"] {
            let path = place.extra(suffix);
            let target = place.0.join("target");
            fs::rename(&path, &target).unwrap();
            symlink(&target, &path).unwrap();
            let error = place.refused();
            assert!(
                matches!(error, StoreError::WrongType(_)),
                "{suffix} {error:?}"
            );
            fs::remove_file(&path).unwrap();
            fs::rename(&target, &path).unwrap();
        }

        let elsewhere = place.0.join("elsewhere");
        fs::rename(place.folder(), &elsewhere).unwrap();
        symlink(&elsewhere, place.folder()).unwrap();
        assert!(matches!(place.refused(), StoreError::WrongType(_)));
        fs::remove_file(place.folder()).unwrap();
        fs::rename(&elsewhere, place.folder()).unwrap();
        place.open().unwrap().close().unwrap();

        // A link to nowhere isn't a missing file.
        fs::remove_file(place.path()).unwrap();
        symlink(place.0.join("nowhere"), place.path()).unwrap();
        assert!(matches!(place.refused(), StoreError::WrongType(_)));
        assert!(!place.0.join("nowhere").exists());
    }

    #[test]
    fn refuses_a_format_it_does_not_know() {
        for format in [0, FORMAT - 1, FORMAT + 1] {
            let place = Place::new(&format!("format-{format}"));
            // The new number is only in the WAL.
            place.crash_after(&format!("PRAGMA user_version = {format}"));
            let error = place.refused();
            assert!(matches!(error, StoreError::UnknownFormat(found) if found == format));

            // And now in the main file.
            let db = Connection::open(place.path()).unwrap();
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            db.close().unwrap();
            assert!(!place.extra("-wal").exists());
            let error = place.refused();
            assert!(matches!(error, StoreError::UnknownFormat(found) if found == format));
        }
    }

    #[test]
    fn only_makes_a_missing_shm_file_while_checking() {
        let place = Place::new("no-shm");
        place.crash_after("PRAGMA user_version = 99");
        fs::remove_file(place.extra("-shm")).unwrap();
        let before = place.files();
        let error = place.open().unwrap_err();
        assert!(matches!(error, StoreError::UnknownFormat(99)));

        let mut after = place.files();
        let (mode, _) = after.remove(&place.extra("-shm")).unwrap();
        assert_eq!(mode, 0o600);
        assert!(after == before);
    }

    #[test]
    fn refuses_damaged_databases() {
        let place = Place::new("damaged");
        place.crash_after("INSERT INTO numbers (n) VALUES (7)");
        let good = fs::read(place.path()).unwrap();
        let mut damaged_inside = good.clone();
        damaged_inside[100 * 1024..108 * 1024].fill(0xFF);

        // With a WAL and without one.
        for _ in 0..2 {
            for bad in [&damaged_inside[..], &good[..good.len() / 2]] {
                place.write(&place.path(), bad);
                let error = place.refused();
                assert!(matches!(error, StoreError::Damaged(_)), "{error:?}");
            }
            let _ = fs::remove_file(place.extra("-wal"));
            let _ = fs::remove_file(place.extra("-shm"));
        }
        place.write(&place.path(), &good);
        place.open().unwrap();
    }

    #[test]
    fn refuses_files_that_are_not_ours() {
        let place = Place::new("not-ours");
        let other = place.0.join("other.sqlite");
        let db = Connection::open(&other).unwrap();
        db.execute_batch("CREATE TABLE theirs (x); PRAGMA user_version = 1;")
            .unwrap();
        db.close().unwrap();
        let other = fs::read(&other).unwrap();
        // Anything too short to have the mark counts too, even if it starts like a database.
        let text = b"not a database ".repeat(500);
        for contents in [&other[..], &text, b"", SQLITE_HEADER, &[0; 4096]] {
            place.write(&place.path(), contents);
            assert!(matches!(place.refused(), StoreError::NotOurs));
        }
    }

    #[test]
    fn refuses_leftovers_of_another_database() {
        let place = Place::new("leftovers");
        for suffix in ["-wal", "-shm", "-journal"] {
            place.write(&place.extra(suffix), b"theirs");
            assert!(matches!(place.refused(), StoreError::Leftover(_)));
            fs::remove_file(place.extra(suffix)).unwrap();
        }
        place.open().unwrap().close().unwrap();
        place.write(&place.extra("-journal"), b"theirs");
        assert!(matches!(place.refused(), StoreError::Leftover(_)));
    }

    #[test]
    fn starts_again_after_an_interrupted_creation() {
        let place = Place::new("interrupted");
        let abandoned = [place.extra(".new-0"), place.extra(".new-1")];
        place.write(&abandoned[0], b"");
        place.write(&abandoned[1], SQLITE_HEADER);
        let before = place.files();
        place.open().unwrap().close().unwrap();

        // The abandoned files are still the same, and nothing else was left behind.
        let mut after = place.files();
        assert!(after.remove(&place.path()).is_some());
        assert!(after == before);

        // Interrupted after it got its real name, but before losing the other one.
        fs::hard_link(place.path(), place.extra(".new-2")).unwrap();
        place.open().unwrap().close().unwrap();
    }

    #[test]
    fn never_replaces_a_file_that_took_the_name() {
        let place = Place::new("taken");
        let target = place.0.join("target");
        fs::write(&target, b"theirs").unwrap();

        // `create` is called directly, as if the file appeared after `open` looked for it.
        place.write(&place.path(), b"theirs");
        let path = place
            .folder()
            .canonicalize()
            .unwrap()
            .join("culprit.sqlite");
        for link in [false, true] {
            if link {
                fs::remove_file(place.path()).unwrap();
                symlink(&target, place.path()).unwrap();
            }
            let error = create(&path, Limits::REAL).unwrap_err();
            assert!(
                matches!(&error, StoreError::Io(error) if error.kind() == io::ErrorKind::AlreadyExists),
                "{error:?}"
            );
            let found = fs::symlink_metadata(place.path()).unwrap();
            assert_eq!(found.file_type().is_symlink(), link);
            assert_eq!(fs::read(place.path()).unwrap(), b"theirs");
        }
    }

    #[test]
    fn uses_the_right_settings_every_time() {
        let place = Place::new("settings");
        for _ in 0..2 {
            let store = place.open().unwrap();
            let setting = |name| store.db.pragma_query_value(None, name, |row| row.get(0));
            let number = |name| -> i64 { setting(name).unwrap() };
            let mode: String = store
                .db
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
            assert_eq!(number("synchronous"), 1);
            assert_eq!(number("checkpoint_fullfsync"), 1);
            assert_eq!(number("cache_size"), -2000);
            // In memory.
            assert_eq!(number("temp_store"), 2);
            assert_eq!(number("foreign_keys"), 1);
            // One second.
            assert_eq!(number("busy_timeout"), 1_000);
            // 180 MB, in pages of 4 KiB.
            assert_eq!(number("max_page_count"), 43_945);
            assert_eq!(number("application_id"), i64::from(MARK));
            assert_eq!(number("user_version"), i64::from(FORMAT));
        }
    }
}
