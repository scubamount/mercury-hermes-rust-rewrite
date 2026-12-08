//! Profiles (app/profiles): each one is its own Hermes — own keys, memory,
//! sessions and settings — living at `<root>/profiles/<name>`. The default
//! profile is the library root itself. Bots are profiles too (Bot Mode), so
//! they are listed, but renamed and deleted from the Bots page.
use crate::Library;
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use std::{fs, path::{Path, PathBuf}, process::Command};

#[derive(Clone, Debug, PartialEq)]
pub struct Profile { pub name: String, pub path: PathBuf, pub is_default: bool, pub is_bot: bool, pub model: String, pub skill_count: usize, pub sessions: usize }

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') && name != "default"
}

pub fn name_for_home(home: &Path) -> &str {
    home.parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
        .and_then(|_| home.file_name()?.to_str())
        .unwrap_or("default")
}

fn is_migration_store(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case("backend_migration") || name.eq_ignore_ascii_case("backend_migration.json")
}

fn map_profile_create_error(error: std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        anyhow::anyhow!("A profile with that name already exists")
    } else {
        error.into()
    }
}

fn describe(name: &str, path: &Path, is_default: bool, is_bot: bool) -> Profile {
    let prefs: serde_json::Value = fs::read(path.join("desktop-preferences.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let skill_count = hermes_engine::skill_catalog::status(path).map(|s| s.installed.difference(&s.disabled).count()).unwrap_or(0);
    let sessions = crate::session_count(path);
    Profile { name: name.into(), path: path.into(), is_default, is_bot, model: prefs["model"].as_str().unwrap_or_default().into(), skill_count, sessions }
}

/// A profile's chat database inside its archive.
const EXPORTED_DATABASE: &str = "mercury-export.db";
/// `_APPLICATION_ID` and `_SCHEMA_VERSION` of the projection in python-host's compat.py.
const PROJECTION_APPLICATION_ID: i64 = 0x4852_5048;
const PROJECTION_VERSION: i64 = 1;
/// A rename records where the profile is going in the registry root before the folder moves and
/// removes the record once the projection is bound. The record is what identifies a moved
/// profile after another profile takes its old name.
const RENAME_RECORD: &str = "profile-rename.json";

/// Locate the registry of a canonical profile home without opening either directory.
pub fn registry_root(home: &Path) -> Result<&Path> {
    if name_for_home(home) == "default" {
        return Ok(home);
    }
    home.parent().and_then(Path::parent).context("A profile folder has no registry")
}

impl Library {
    /// The library that holds every profile. A named profile's home is `<root>/profiles/<name>`;
    /// its own folder holds no other profiles, so listing or creating them there would make a
    /// nested registry.
    pub fn registry(&self) -> Result<Library> {
        let root = registry_root(self.root())?;
        if root == self.root() {
            return Ok(self.clone());
        }
        Library::open(root)
    }
    fn profiles_dir(&self) -> PathBuf { self.root().join("profiles") }
    pub(crate) fn lock_profiles(&self) -> Result<fs::File> {
        let path = self.root().join("profiles.lock");
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            ensure!(metadata.file_type().is_file(), "Profile lock must be a regular file");
        }
        let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        lock.lock_exclusive()?;
        Ok(lock)
    }
    pub(crate) fn ensure_profiles_dir(&self) -> Result<PathBuf> {
        let path = self.profiles_dir();
        fs::create_dir_all(&path)?;
        ensure!(fs::symlink_metadata(&path)?.file_type().is_dir(), "Profiles must be stored in a regular directory");
        Ok(path)
    }
    pub fn profiles(&self) -> Result<Vec<Profile>> {
        let bots: Vec<String> = self.bots().unwrap_or_default().into_iter().map(|b| b.name).collect();
        let mut out = vec![describe("default", self.root(), true, false)];
        if let Ok(entries) = fs::read_dir(self.profiles_dir()) {
            let mut named: Vec<_> = entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).filter_map(|e| e.file_name().into_string().ok()).filter(|n| valid_name(n)).collect();
            named.sort();
            for name in named { let is_bot = bots.contains(&name); out.push(describe(&name, &self.profiles_dir().join(&name), false, is_bot)); }
        }
        Ok(out)
    }

    /// Describe the profile that owns this library without opening its registry.
    pub fn current_profile(&self) -> Profile {
        let name = name_for_home(self.root());
        describe(name, self.root(), name == "default", false)
    }

    pub fn profile_path(&self, name: &str) -> Result<PathBuf> {
        if name == "default" { return Ok(self.root().to_owned()); }
        ensure!(valid_name(name), "Lowercase letters, digits, hyphens and underscores. Must start with a letter or digit.");
        Ok(self.profiles_dir().join(name))
    }
    pub fn create_profile(&self, name: &str) -> Result<Profile> {
        let _lock = self.lock_profiles()?;
        // A rename stopped before it bound its projection is finished before its old name is handed
        // to a new profile, or nothing would identify the profile that moved away.
        self.finish_pending_rename(|record| record.from == name)?;
        let path = self.profile_path(name)?;
        ensure!(!self.bots()?.iter().any(|bot| bot.name == name), "A bot with that name already exists");
        ensure!(name != "default" && !path.exists(), "A profile with that name already exists");
        self.ensure_profiles_dir()?;
        fs::create_dir(&path).map_err(map_profile_create_error)?;
        Ok(describe(name, &path, false, false))
    }
    pub fn rename_profile(&self, from: &str, to: &str) -> Result<()> {
        let _lock = self.lock_profiles()?;
        self.finish_pending_rename(|_| true)?;
        ensure!(from != "default", "The default profile can't be renamed");
        ensure!(!self.bots()?.iter().any(|b| b.name == from), "Rename bots from the Bots page");
        let (a, b) = (self.profile_path(from)?, self.profile_path(to)?);
        ensure!(a.is_dir(), "No such profile");
        ensure!(!b.exists(), "A profile with that name already exists");
        // The record goes down before the move and the binding finishes after it: everything before
        // the move is undone, everything after it is finished.
        let projection = self.record_rename(from, to)?;
        if let Err(error) = fs::rename(&a, &b) {
            // The move never happened, so the record has nothing to finish.
            if projection { let _ = clear_rename_record(self.root()); }
            return Err(error.into());
        }
        self.bind_rename(to, projection)
    }

    /// Read the projection and record where the profile is going, before its folder moves. The move
    /// stays the commit point; the record is what lets a later open identify the moved profile even
    /// when its old name has been given to a new one in the meantime. Returns whether the projection
    /// has to be bound after the move.
    fn record_rename(&self, from: &str, to: &str) -> Result<bool> {
        // The projection is read, never written, here: one this app cannot bind refuses the rename
        // while the profile is still where it is.
        let projection = projection_owner(&self.profile_path(from)?)?.is_some();
        if projection { write_rename_record(self.root(), from, to)?; }
        Ok(projection)
    }

    /// Bind the moved profile's projection to the folder that exists, then drop the record.
    fn bind_rename(&self, to: &str, projection: bool) -> Result<()> {
        if !projection { return Ok(()) }
        bind_projection(&self.profile_path(to)?).context("Profile renamed, but its memory session projection could not be bound; reopening the profile finishes it")?;
        let _ = clear_rename_record(self.root());
        Ok(())
    }

    /// Finish a rename this registry recorded and then stopped, and bind a projection left naming a
    /// folder this store no longer has. A rename binds the projection after it moves the folder, so
    /// a process that stops in between leaves the old name behind and the memory host then refuses
    /// the profile. The record names the destination, so the old name being reused cannot hide it.
    /// What the record does not explain is repaired only where the repair is narrow: this app's
    /// projection, a name inside this profile store, and nothing at the recorded name, so a profile
    /// copied from another installation stays as it is for the host to refuse. Repeating either
    /// step does nothing.
    ///
    /// `held` is the registry lock when the caller already holds it: an export opens the profile it
    /// is archiving, and must not wait for a lock it owns. Otherwise the recovery takes the lock and
    /// keeps it across the read, the binding and the cleanup, because a record read without it can be
    /// out of date by the time it is cleared: a locked mutation finishes that repair and records a
    /// newer rename, and removing the record "the one that was read" would delete the newer one.
    pub(crate) fn recover_projection_binding(&self, held: Option<&fs::File>) -> Result<()> {
        if name_for_home(self.root()) == "default" { return Ok(()) }
        let Some(registry) = self.root().parent().and_then(Path::parent) else { return Ok(()) };
        // An open usually has nothing to repair, and taking the registry lock on every profile open
        // would serialize opens behind a running export. This look is read-only; the decision below
        // is made again under the lock, against the record the registry holds then.
        if !self.repair_pending(registry) { return Ok(()) }
        let _lock = match held { Some(_) => None, None => Some(lock_registry(registry)?) };
        // The record sits in the registry root, one level above `profiles/`.
        finish_recorded_rename(registry, |record| record.to == name_for_home(self.root()))?;
        self.repair_stale_projection()
    }

    /// Whether opening this profile has anything to decide at all: a rename record this store holds,
    /// or a projection that names a folder other than this one.
    fn repair_pending(&self, registry: &Path) -> bool {
        if fs::symlink_metadata(rename_record_path(registry)).is_ok() { return true }
        // A file this app cannot read names no folder it may bind, so it is not a reason to take the
        // lock: the pass under it reports the file, and the open goes on either way.
        projection_owner(self.root()).is_ok_and(|owner| owner.is_some_and(|owner| ordinary(Path::new(&owner)) != ordinary(self.root())))
    }

    /// The repair that needs no record: this app's projection, a name inside this profile store, and
    /// nothing at the name it still records.
    fn repair_stale_projection(&self) -> Result<()> {
        let Some(owner) = projection_owner(self.root())? else { return Ok(()) };
        let (owner, home) = (ordinary(Path::new(&owner)), ordinary(self.root()));
        if owner == home { return Ok(()) }
        let Some(parent) = home.parent() else { return Ok(()) };
        let recorded = owner.parent().and_then(|parent| fs::canonicalize(parent).ok()).map(|parent| ordinary(&parent));
        if recorded.as_deref() != Some(parent) { return Ok(()) }
        if owner.exists() { return Ok(()) }
        bind_projection(self.root())
    }

    /// Finish a rename recorded in this library's registry, when `allowed` accepts it. A profile's own
    /// library records nothing, so only the registry acts.
    fn finish_pending_rename(&self, allowed: impl Fn(&RenameRecord) -> bool) -> Result<()> {
        if name_for_home(self.root()) != "default" { return Ok(()) }
        finish_recorded_rename(self.root(), allowed)
    }
    pub fn profile_path_for_deletion(&self, name: &str) -> Result<PathBuf> {
        ensure!(name != "default", "The default profile can't be deleted");
        ensure!(!self.bots()?.iter().any(|b| b.name == name), "Delete bots from the Bots page");
        let path = self.profile_path(name)?;
        ensure!(path.is_dir(), "No such profile");
        ensure!(
            fs::canonicalize(&path)? == path,
            "The profile directory must be inside the local profile store"
        );
        Ok(path)
    }

    pub fn delete_profile(&self, name: &str) -> Result<()> {
        self.delete_profile_with_cleanup(name, |_| Ok(()))
    }

    /// Run host cleanup while profile directory mutations are fenced.
    pub fn delete_profile_with_cleanup(&self, name: &str, cleanup: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        let _lock = self.lock_profiles()?;
        let profile = self.profile_path_for_deletion(name)?;
        cleanup(&profile)?;
        hermes_engine::plugins::remove_dir(&profile)
    }
    pub fn profile_soul(&self, name: &str) -> Result<String> { Ok(fs::read_to_string(self.profile_path(name)?.join("SOUL.md")).unwrap_or_default()) }
    pub fn set_profile_soul(&self, name: &str, text: &str) -> Result<()> {
        let path = self.profile_path(name)?;
        fs::create_dir_all(&path)?;
        let file = tempfile::NamedTempFile::new_in(&path)?;
        fs::write(file.path(), text)?;
        file.persist(path.join("SOUL.md"))?;
        Ok(())
    }
    /// A `.tar.gz` of one named profile (its sessions, memory, settings, keys).
    pub fn export_profile(&self, name: &str, dest: &Path) -> Result<()> {
        ensure!(name != "default", "Back up the default profile from Settings › Backup");
        // Exports share one database copy inside the profile: another export could remove it while
        // this one archives it, leaving an archive with no chats that still reports success.
        let _lock = self.lock_profiles()?;
        let profile = self.profile_path(name)?;
        ensure!(profile.is_dir(), "No such profile");
        // The database and its companions may change while tar reads them, so a copy goes instead.
        let copy = profile.join(EXPORTED_DATABASE);
        // The profile's catalog stays locked from the snapshot until tar has read every chat
        // folder: a chat deleted in between would leave a catalog entry with no folder, which the
        // restored profile refuses to open.
        let archive = Library::open_holding(&profile, Some(&_lock))?.holding_catalog(|| {
            let _ = fs::remove_file(&copy);
            hermes_engine::db::snapshot(&profile, &copy)?;
            // The archive holds the profile's chats and settings: tar fills a private file, which
            // then takes the chosen name.
            let parent = dest.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let archive = tempfile::NamedTempFile::new_in(parent).context("Could not write the profile archive")?.into_temp_path();
            // The live database and its companions sit at the profile's top level only: they are
            // left out by naming everything else, so a user's file with a similar name anywhere in
            // the profile is still exported. tar's exclusion patterns match at every depth.
            let mut members = Vec::new();
            for entry in fs::read_dir(&profile)? {
                let entry = entry?.file_name();
                if !is_migration_store(&entry) && !entry.to_string_lossy().starts_with(hermes_engine::db::FILE) {
                    members.push(Path::new(name).join(entry));
                }
            }
            // The catalog lock makes the member list nonempty even for a new profile.
            // The managed Reliquary enrollment is installation-local; a restored profile enrolls anew.
            let status = Command::new("tar").arg(format!("--exclude={name}/plugin-data/reliquary-storage.json")).arg("-czf").arg(&archive).arg("-C").arg(self.profiles_dir()).args(&members).status();
            let _ = fs::remove_file(&copy);
            ensure!(status.context("tar is not available")?.success(), "Could not write the profile archive");
            Ok(archive)
        })?;
        archive.persist(dest).context("Could not write the profile archive")?;
        Ok(())
    }
    /// Import an archive made by `export_profile`; returns the profile's name.
    pub fn import_profile(&self, archive: &Path) -> Result<String> {
        let _lock = self.lock_profiles()?;
        self.finish_pending_rename(|_| true)?;
        // Everything that can fail runs in staging; the move publishes a profile already bound to the
        // folder it will occupy.
        let (staging, name) = self.stage_import(archive)?;
        fs::rename(staging.path().join(&name), self.profiles_dir().join(&name)).context("Could not add the imported profile")?;
        Ok(name)
    }

    /// Unpack an archive beside the profiles, validate it and bind its projection to the name it will
    /// be published under. The caller publishes it with one move; dropping the staging directory
    /// instead leaves no profile behind.
    fn stage_import(&self, archive: &Path) -> Result<(tempfile::TempDir, String)> {
        let listing = Command::new("tar").arg("-tzf").arg(archive).output().context("tar is not available")?;
        ensure!(listing.status.success(), "That file is not a profile archive");
        let entries = String::from_utf8_lossy(&listing.stdout).into_owned();
        let mut tops = entries.lines().filter_map(|l| l.trim_start_matches("./").split('/').next()).filter(|t| !t.is_empty()).collect::<Vec<_>>();
        tops.sort(); tops.dedup();
        let [name] = tops.as_slice() else { bail!("A profile archive holds exactly one profile folder") };
        ensure!(valid_name(name), "The archive's profile name is not valid");
        ensure!(!entries.lines().any(|l| l.starts_with('/') || l.split('/').any(|p| p == "..")), "The archive has unsafe paths");
        // Hard links are checked from the listing, which every platform's tar can report: Windows
        // offers no stable link count to check after unpacking.
        let verbose = Command::new("tar").arg("-tvzf").arg(archive).output().context("tar is not available")?;
        ensure!(verbose.status.success(), "That file is not a profile archive");
        // A hard link inside the profile (a package cache, say) is safe once unpacked as a copy of
        // its own; one naming anything outside the profile folder is refused.
        // Only a hard-link entry (its mode starts with `h`) names a target. Its own name may also
        // contain " link to ", so every reading of the line must keep the target inside.
        let inside = |target: &str| target.trim_start_matches("./").strip_prefix(&format!("{name}/")).is_some_and(|rest| !rest.split('/').any(|part| part == ".."));
        let listing = String::from_utf8_lossy(&verbose.stdout);
        ensure!(listing.lines().filter(|line| line.starts_with('h'))
            .all(|line| line.match_indices(" link to ").all(|(at, separator)| inside(line[at + separator.len()..].trim()))),
            "The archive holds a hard link to a file outside its profile");
        ensure!(!self.profiles_dir().join(name).exists(), "A profile named {name} already exists");
        ensure!(!self.bots()?.iter().any(|bot| bot.name == *name), "A bot with that name already exists");
        self.ensure_profiles_dir()?;
        // Unpacked beside the profiles first: a link in the archive would let the profile read,
        // chmod or overwrite a file outside it, so nothing appears until the whole tree passes.
        // The staging name is not a valid profile name, so the profile list never shows it.
        let staging = tempfile::Builder::new().prefix(".import-").tempdir_in(self.profiles_dir())?;
        // The managed store is installation-local. An archive restores the profile, which enrolls anew.
        let status = Command::new("tar").arg(format!("--exclude={name}/plugin-data/reliquary-storage.json")).arg("-xzf").arg(archive).arg("-C").arg(staging.path()).status()?;
        ensure!(status.success(), "Could not unpack the profile archive");
        let unpacked = staging.path().join(name);
        ensure!(fs::symlink_metadata(&unpacked)?.is_dir(), "A profile archive holds one profile folder, not a file");
        // An export keeps workspace links such as npm's executable links. Followed, one could reach
        // outside the profile, so they are left out; npm recreates them.
        drop_links(&unpacked)?;
        for entry in fs::read_dir(&unpacked)? {
            let entry = entry?;
            if is_migration_store(&entry.file_name()) {
                if entry.file_type()?.is_dir() { fs::remove_dir_all(entry.path())?; }
                else { fs::remove_file(entry.path())?; }
            }
        }
        separate_hard_links(&unpacked)?;
        ensure!(only_folders_and_files(&unpacked)?, "The archive holds links, which a profile archive never does");
        // The profile is finished in staging, so a failure leaves no half-imported profile blocking
        // a retry under the same name.
        let copy = unpacked.join(EXPORTED_DATABASE);
        if copy.is_file() {
            let database = unpacked.join(hermes_engine::db::FILE);
            fs::rename(copy, &database)?;
            // An archive from an earlier version stored the copy readable by everyone.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&database, fs::Permissions::from_mode(0o600))?;
            }
        }
        // The staged copy is bound to the folder it will occupy before that folder is published, so a
        // stop after the move can no longer leave the import naming the registry it came from.
        self.bind_staged_import(&unpacked, name)?;
        Ok((staging, name.to_string()))
    }

    /// Bind an imported profile while it is still in staging: the destination does not exist yet, so
    /// its folder is resolved through this store's profiles directory.
    fn bind_staged_import(&self, unpacked: &Path, name: &str) -> Result<()> {
        if projection_owner(unpacked)?.is_none() { return Ok(()) }
        let home = fs::canonicalize(self.profiles_dir())?.join(name);
        bind_projection_at(unpacked, &home).context("Could not bind the imported profile's memory session projection")
    }
}

/// The Python memory host's session projection (`state.db`) records the profile folder it belongs
/// to and refuses to open anywhere else. Reading it never changes it, so a move can validate the
/// projection first and bind it afterwards. `None` means no file, or one this app did not make:
/// both are left where they are for the host to refuse.
fn projection_owner(profile: &Path) -> Result<Option<String>> {
    let path = profile.join("state.db");
    if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) { return Ok(None) }
    // A damaged file is not a projection this app can bind; the host refuses it either way.
    let Ok(db) = rusqlite::Connection::open(&path) else { return Ok(None) };
    let owned = db.query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0)).is_ok_and(|id| id == PROJECTION_APPLICATION_ID)
        && db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)).is_ok_and(|version| version == PROJECTION_VERSION);
    if !owned { return Ok(None) }
    let owners: Vec<String> = db.prepare("SELECT home FROM projection_owner")
        .and_then(|mut rows| rows.query_map([], |row| row.get(0))?.collect())
        .unwrap_or_default();
    // One row is the host's own invariant; binding a projection that names no single folder would
    // leave it silent about where the profile now lives.
    let [owner] = owners.as_slice() else { bail!("The memory session projection does not name exactly one profile") };
    Ok(Some(owner.clone()))
}

/// Point an app-owned projection at the folder it occupies now.
fn bind_projection(profile: &Path) -> Result<()> {
    bind_projection_at(profile, &fs::canonicalize(profile)?)
}

/// Point an app-owned projection at `home`. A staged import is bound before it is published, so the
/// folder it names does not exist yet and the caller resolves it.
fn bind_projection_at(profile: &Path, home: &Path) -> Result<()> {
    let home = ordinary(home);
    let db = rusqlite::Connection::open(profile.join("state.db")).context("Could not update the memory session projection")?;
    db.execute("UPDATE projection_owner SET home = ?1", [home.to_string_lossy()]).context("Could not update the memory session projection")?;
    Ok(())
}

/// A rename's destination, recorded before the folder moves so an interrupted one can still be
/// finished after its old name is reused.
#[derive(serde::Serialize, serde::Deserialize)]
struct RenameRecord { from: String, to: String }

/// The registry's mutation lock, reached from the registry path: every change to the profile folders
/// and to the rename record takes it, and so does an open that has something to repair, so a record is
/// read, applied and cleared without another mutation replacing it in between.
fn lock_registry(registry: &Path) -> Result<fs::File> { Library { root: registry.to_owned() }.lock_profiles() }

fn rename_record_path(registry: &Path) -> PathBuf { registry.join(RENAME_RECORD) }

fn write_rename_record(registry: &Path, from: &str, to: &str) -> Result<()> {
    // The record only has to be complete before the move. A torn write reads as no record, and at
    // that point the folder has not moved, so there is nothing to finish.
    let body = serde_json::to_vec(&RenameRecord { from: from.into(), to: to.into() })?;
    fs::write(rename_record_path(registry), body).context("Could not record the profile rename")?;
    Ok(())
}

/// Remove the record this pass read and judged, and only that one. A newer mutation replaces the
/// file with a record of its own, so clearing whatever sits at the path would lose the newer rename's
/// recovery; the registry lock keeps a replacement from landing between the read and the removal, and
/// the comparison keeps a caller that holds no lock from removing a record it never judged.
fn clear_judged_rename_record(registry: &Path, record: &RenameRecord) -> Result<()> {
    let Ok(body) = fs::read(rename_record_path(registry)) else { return Ok(()) };
    match serde_json::from_slice::<RenameRecord>(&body) {
        Ok(current) if current.from == record.from && current.to == record.to => clear_rename_record(registry),
        _ => Ok(()),
    }
}

fn clear_rename_record(registry: &Path) -> Result<()> {
    match fs::remove_file(rename_record_path(registry)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Finish a rename whose record is still in the registry. The record names the destination, so a
/// destination that exists is the profile that moved there, whatever now sits at the old name; a
/// destination that does not exist means the move never landed and there is nothing to bind.
/// `allowed` decides whether this caller may judge the record at all. Opening a profile has no lock,
/// so it may only finish a record that names it as the destination, and creating a name may only
/// finish one recorded under it; only the locked mutations may finish any record, because a rename
/// in flight has recorded its destination without having moved the folder yet.
fn finish_recorded_rename(registry: &Path, allowed: impl Fn(&RenameRecord) -> bool) -> Result<()> {
    let Ok(body) = fs::read(rename_record_path(registry)) else { return Ok(()) };
    let Ok(record) = serde_json::from_slice::<RenameRecord>(&body) else { return Ok(()) };
    if !valid_name(&record.from) || !valid_name(&record.to) { return clear_rename_record(registry) }
    if !allowed(&record) { return Ok(()) }
    let destination = registry.join("profiles").join(&record.to);
    if destination.is_dir() {
        if let Some(owner) = projection_owner(&destination)? {
            let home = ordinary(&fs::canonicalize(&destination)?);
            if ordinary(Path::new(&owner)) != home { bind_projection_at(&destination, &home)?; }
        }
    }
    clear_judged_rename_record(registry, &record)
}

/// The memory host stores and compares the ordinary drive or UNC path, while Windows canonicalizes to
/// the verbatim `\\?\C:\...` form. No real path on another platform carries the prefix, so the rewrite
/// runs everywhere and one test can pin it on every platform.
fn ordinary(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"\\\\?\\UNC\\") {
        return PathBuf::from(format!("\\\\{}", &raw[8..]));
    }
    if let Some(rest) = raw.strip_prefix("\\\\?\\") {
        let bytes = rest.as_bytes();
        if bytes.len() > 2 && bytes[1] == b':' && bytes[2] == b'\\' { return PathBuf::from(rest) }
    }
    path.to_owned()
}

/// Give every hard-linked file in the tree a copy of its own, so writing one name never changes
/// another. Windows offers no stable link count; there the archive check above is the guard.
fn separate_hard_links(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            separate_hard_links(&entry.path())?;
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if kind.is_file() && entry.metadata()?.nlink() > 1 {
                let copy = tempfile::NamedTempFile::new_in(path)?;
                fs::copy(entry.path(), copy.path())?;
                fs::set_permissions(copy.path(), entry.metadata()?.permissions())?;
                copy.persist(entry.path())?;
            }
        }
    }
    Ok(())
}

/// Remove every symbolic link in the tree without following any.
fn drop_links(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            fs::remove_file(entry.path()).or_else(|_| fs::remove_dir(entry.path()))?;
        } else if kind.is_dir() {
            drop_links(&entry.path())?;
        }
    }
    Ok(())
}

/// Whether the tree holds only folders and files with no other names: a symbolic link, or a file
/// hard-linked to one elsewhere, would reach outside the profile.
fn only_folders_and_files(path: &Path) -> Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            if !only_folders_and_files(&entry?.path())? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 {
            return Ok(false);
        }
    }
    Ok(metadata.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn listed(library: &Library) -> Vec<String> {
        library.profiles().unwrap().into_iter().map(|profile| profile.name).collect()
    }
    #[test]
    fn import_at_the_original_path_leaves_native_memory_ready_for_fresh_enrollment() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let existing = root.path().join("export/work/plugin-data");
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("reliquary-storage.json"), "retired registration").unwrap();
        fs::write(existing.join("preferences.json"), "{}").unwrap();
        let archive = root.path().join("work.tar.gz");
        assert!(Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(root.path().join("export"))
            .arg("work").status().unwrap().success());
        library.import_profile(&archive).unwrap();
        let data = library.profile_path("work").unwrap().join("plugin-data");
        assert!(!data.join("reliquary-storage.json").exists());
        assert!(data.join("preferences.json").is_file());
    }

    #[test]
    fn an_export_leaves_out_the_native_memory_enrollment() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let data = library.create_profile("work").unwrap().path.join("plugin-data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("reliquary-storage.json"), "installation-local registration").unwrap();
        fs::write(data.join("preferences.json"), "{}").unwrap();
        let archive = root.path().join("work.tar.gz");
        library.export_profile("work", &archive).unwrap();
        let listing = Command::new("tar").arg("-tzf").arg(&archive).output().unwrap();
        let listing = String::from_utf8(listing.stdout).unwrap();
        assert!(listing.lines().any(|path| path == "work/plugin-data/preferences.json"));
        assert!(!listing.lines().any(|path| path == "work/plugin-data/reliquary-storage.json"));
    }

    #[test]
    fn profile_archives_leave_host_migration_files_at_the_source() {
        let source = tempfile::tempdir().unwrap();
        let receiver = tempfile::tempdir().unwrap();
        let library = Library::open(source.path()).unwrap();
        let profile = library.create_profile("work").unwrap().path;
        for directory in ["backend_migration", "project/backend_migration"] {
            fs::create_dir_all(profile.join(directory)).unwrap();
            fs::write(profile.join(directory).join("env.bak"), directory).unwrap();
        }
        fs::write(profile.join("Backend_Migration.JSON"), "source state").unwrap();
        let exported = source.path().join("export.tar.gz");
        library.export_profile("work", &exported).unwrap();
        let output = Command::new("tar").arg("-tzf").arg(&exported).output().unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8(output.stdout).unwrap();
        assert!(!listing.lines().any(|line| line.to_ascii_lowercase().starts_with("work/backend_migration")));
        assert!(!listing.lines().any(|line| line.starts_with(&format!("work/{}", hermes_engine::db::FILE))));
        assert!(listing.lines().any(|line| line == format!("work/{EXPORTED_DATABASE}")));
        assert!(listing.lines().any(|line| line == "work/project/backend_migration/env.bak"));

        let old = source.path().join("old.tar.gz");
        assert!(Command::new("tar").arg("-czf").arg(&old).arg("-C").arg(library.profiles_dir())
            .arg("work").status().unwrap().success());
        let other = Library::open(receiver.path()).unwrap();
        other.import_profile(&old).unwrap();
        let restored = other.profile_path("work").unwrap();
        assert!(!restored.join("backend_migration").exists());
        assert!(!restored.join("Backend_Migration.JSON").exists());
        assert_eq!(fs::read_to_string(restored.join("project/backend_migration/env.bak")).unwrap(),
            "project/backend_migration");
        assert!(profile.join("backend_migration/env.bak").is_file());
    }

    #[test]
    fn default_and_named_profiles_see_the_same_registry_sibling() {
        let root = tempfile::tempdir().unwrap();
        let default = Library::open(root.path().join("owner/library")).unwrap();
        let work = Library::open(default.create_profile("work").unwrap().path).unwrap();
        let sibling = default.create_profile("sibling").unwrap();

        for (caller, library) in [("default", &default), ("work", &work)] {
            let profiles = library.registry().unwrap().profiles().unwrap();
            let observed = profiles.iter().find(|profile| profile.name == sibling.name);
            assert_eq!(
                observed.map(|profile| &profile.path),
                Some(&sibling.path),
                "{caller} should see the owning registry's sibling",
            );
        }
    }

    #[test]
    fn simultaneous_profile_creates_publish_one_profile() {
        let root = tempfile::tempdir().unwrap();
        let first = Library::open(root.path()).unwrap();
        let second = Library::open(root.path()).unwrap();
        let start = std::sync::Barrier::new(2);
        let create = |library: &Library| {
            start.wait();
            library.create_profile("work")
        };

        let (a, b) = std::thread::scope(|scope| {
            let contender = scope.spawn(|| create(&first));
            let result = create(&second);
            (contender.join().unwrap(), result)
        });
        let (profile, conflict) = match (a, b) {
            (Ok(profile), Err(conflict)) | (Err(conflict), Ok(profile)) => (profile, conflict),
            _ => panic!("Exactly one profile creation must succeed"),
        };
        assert_eq!(conflict.to_string(), "A profile with that name already exists");
        assert_eq!(profile.path, first.profile_path("work").unwrap());
        let names: Vec<_> = second.profiles().unwrap().into_iter().map(|profile| profile.name).collect();
        assert_eq!(names, ["default", "work"]);
    }

    #[test]
    fn profile_create_error_mapping_preserves_non_duplicate_filesystem_errors() {
        let duplicate = map_profile_create_error(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
        assert_eq!(duplicate.to_string(), "A profile with that name already exists");
        assert_eq!(format!("{duplicate:#}"), "A profile with that name already exists");

        let denied = map_profile_create_error(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        ));
        assert_ne!(denied.to_string(), "A profile with that name already exists");
        assert!(denied.to_string().contains("permission denied"));
        assert!(format!("{denied:#}").contains("permission denied"));
        assert_eq!(
            denied.downcast_ref::<std::io::Error>().map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied),
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_profile_reports_unwritable_profiles_directory_instead_of_duplicate() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePermissions(PathBuf);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
        }

        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let profiles_dir = library.profiles_dir();
        fs::create_dir_all(&profiles_dir).unwrap();
        let _restore = RestorePermissions(profiles_dir.clone());
        fs::set_permissions(&profiles_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let error = library.create_profile("work").unwrap_err();
        assert_ne!(error.to_string(), "A profile with that name already exists");
        assert_ne!(format!("{error:#}"), "A profile with that name already exists");
        assert_eq!(
            error.downcast_ref::<std::io::Error>().map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied),
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_profile_reports_already_exists_for_occupied_destination() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let profiles_dir = library.profiles_dir();
        fs::create_dir_all(&profiles_dir).unwrap();
        // A dangling symlink makes `path.exists()` false while `fs::create_dir` fails with AlreadyExists.
        std::os::unix::fs::symlink(root.path().join("missing"), profiles_dir.join("work")).unwrap();
        let error = library.create_profile("work").unwrap_err();
        assert_eq!(error.to_string(), "A profile with that name already exists");
    }

    #[test]
    fn create_rename_soul_export_import_delete() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        assert_eq!(library.profiles().unwrap().len(), 1, "just the default");
        library.create_profile("work").unwrap();
        assert!(library.create_profile("work").is_err() && library.create_profile("Bad Name").is_err() && library.create_profile("default").is_err());
        library.set_profile_soul("work", "You are focused.").unwrap();
        library.rename_profile("work", "office").unwrap();
        assert_eq!(library.profile_soul("office").unwrap(), "You are focused.");
        let chat = Library::open(library.profile_path("office").unwrap()).unwrap().create_session(None, Some("Exported chat")).unwrap();
        let (_open, _) = hermes_engine::ConversationWriter::open(&chat.directory).unwrap();
        let archive = dir.path().join("office.tar.gz");
        library.export_profile("office", &archive).unwrap();
        drop(_open);
        library.delete_profile("office").unwrap();
        assert_eq!(library.import_profile(&archive).unwrap(), "office");
        let imported = Library::open(library.profile_path("office").unwrap()).unwrap();
        assert_eq!(imported.session(&chat.id).unwrap().title, "Exported chat");
        assert!(!imported.root().join(EXPORTED_DATABASE).exists());
        assert!(library.import_profile(&archive).is_err(), "no overwrite");
        let names: Vec<_> = library.profiles().unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["default", "office"]);
        assert!(library.delete_profile("default").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_exported_profile_and_its_imported_chats_stay_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        library.create_profile("work").unwrap();
        let profile = library.profile_path("work").unwrap();
        Library::open(&profile).unwrap().create_session(None, Some("Private chat")).unwrap();
        let archive = dir.path().join("work.tar.gz");
        library.export_profile("work", &archive).unwrap();
        assert_eq!(mode(&archive), 0o600, "the archive holds the profile's chats");
        assert!(!profile.join(EXPORTED_DATABASE).exists());
        library.delete_profile("work").unwrap();
        library.import_profile(&archive).unwrap();
        assert_eq!(mode(&profile.join(hermes_engine::db::FILE)), 0o600);

        // An archive from an earlier version stored its copy readable by everyone.
        let staging = tempfile::tempdir().unwrap();
        fs::create_dir(staging.path().join("old")).unwrap();
        hermes_engine::db::snapshot(&profile, &staging.path().join("old").join(EXPORTED_DATABASE)).unwrap();
        fs::set_permissions(staging.path().join("old").join(EXPORTED_DATABASE), fs::Permissions::from_mode(0o644)).unwrap();
        let old = dir.path().join("old.tar.gz");
        assert!(Command::new("tar").arg("-czf").arg(&old).arg("-C").arg(staging.path()).arg("old").status().unwrap().success());
        library.import_profile(&old).unwrap();
        assert_eq!(mode(&library.profile_path("old").unwrap().join(hermes_engine::db::FILE)), 0o600);
        assert!(hermes_engine::db::open_existing(&library.profile_path("old").unwrap()).unwrap().is_some());
    }

    #[test]
    fn concurrent_exports_each_hold_the_chats() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        library.create_profile("work").unwrap();
        Library::open(library.profile_path("work").unwrap()).unwrap().create_session(None, Some("Kept chat")).unwrap();
        let archives: Vec<_> = (0..6).map(|i| dir.path().join(format!("work-{i}.tar.gz"))).collect();
        std::thread::scope(|scope| {
            for archive in &archives {
                let root = dir.path();
                scope.spawn(move || Library::open(root).unwrap().export_profile("work", archive).unwrap());
            }
        });
        for archive in &archives {
            let listing = Command::new("tar").arg("-tzf").arg(archive).output().unwrap();
            let entries = String::from_utf8_lossy(&listing.stdout);
            assert!(entries.lines().any(|l| l.trim_start_matches("./") == format!("work/{EXPORTED_DATABASE}")), "{}: {entries}", archive.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_exported_profile_with_workspace_links_imports_again() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let profile = library.create_profile("work").unwrap();
        let bin = profile.path.join("workspace/node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("../tool.js"), "run").unwrap();
        std::os::unix::fs::symlink("../tool.js", bin.join("tool")).unwrap();
        let archive = dir.path().join("work.tar.gz");
        library.export_profile("work", &archive).unwrap();
        library.delete_profile("work").unwrap();
        assert_eq!(library.import_profile(&archive).unwrap(), "work");
        let restored = library.profile_path("work").unwrap();
        assert_eq!(fs::read_to_string(restored.join("workspace/node_modules/tool.js")).unwrap(), "run");
        assert!(fs::symlink_metadata(restored.join("workspace/node_modules/.bin/tool")).is_err());
    }

    #[test]
    fn a_single_file_archive_reserves_no_profile_name() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let staging = tempfile::tempdir().unwrap();
        fs::write(staging.path().join("lonely"), "not a profile").unwrap();
        let archive = dir.path().join("lonely.tar.gz");
        assert!(Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(staging.path()).arg("lonely").status().unwrap().success());
        assert!(library.import_profile(&archive).is_err());
        assert!(fs::symlink_metadata(library.profile_path("lonely").unwrap()).is_err());
        library.create_profile("lonely").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_archives_import_without_reaching_outside_the_profile() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(&dir.path().join("home")).unwrap();
        let outside = dir.path().join("private.txt");
        fs::write(&outside, "secret").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
        let pack = |name: &str, link: &dyn Fn(&Path)| {
            let staging = tempfile::tempdir().unwrap();
            let profile = staging.path().join(name);
            fs::create_dir(&profile).unwrap();
            link(&profile);
            let archive = dir.path().join(format!("{name}.tar.gz"));
            assert!(Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(staging.path()).arg(name).status().unwrap().success());
            archive
        };
        let symlinked = pack("symlinked", &|profile| {
            std::os::unix::fs::symlink(&outside, profile.join(EXPORTED_DATABASE)).unwrap();
            std::os::unix::fs::symlink(&outside, profile.join("SOUL.md")).unwrap();
        });
        let hard_linked = pack("hard-linked", &|profile| {
            fs::write(profile.join("notes.md"), "x").unwrap();
            fs::hard_link(profile.join("notes.md"), profile.join("SOUL.md")).unwrap();
        });
        // Symbolic links are left out of the imported profile; hard links refuse the archive.
        assert_eq!(library.import_profile(&symlinked).unwrap(), "symlinked");
        let imported = library.profile_path("symlinked").unwrap();
        for name in ["SOUL.md", EXPORTED_DATABASE, hermes_engine::db::FILE] {
            assert!(fs::symlink_metadata(imported.join(name)).is_err(), "{name} is not imported as a link");
        }
        // A hard link within the profile imports as two separate files.
        assert_eq!(library.import_profile(&hard_linked).unwrap(), "hard-linked");
        let linked = library.profile_path("hard-linked").unwrap();
        fs::write(linked.join("SOUL.md"), "changed").unwrap();
        assert_eq!(fs::read_to_string(linked.join("notes.md")).unwrap(), "x", "writing one name leaves the other alone");
        assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        let names: Vec<_> = library.profiles().unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["default", "hard-linked", "symlinked"]);
        assert_eq!(fs::read_dir(library.root().join("profiles")).unwrap().count(), 2, "no staging left behind");
    }

    #[test]
    fn an_export_keeps_every_user_file_and_restores_a_wal_database() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        let named = source.create_profile("work").unwrap();
        let profile = Library::open(&named.path).unwrap();
        let chat = profile.create_session(None, Some("chat")).unwrap();
        let workspace = chat.directory.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("mercury.db.notes"), "important").unwrap();
        fs::write(named.path.join("a link to notes.txt"), "notes").unwrap();
        let archive = dir.path().join("work.tar.gz");
        source.export_profile("work", &archive).unwrap();
        let target = Library::open(dir.path().join("target")).unwrap();
        target.import_profile(&archive).unwrap();
        let home = target.profile_path("work").unwrap();
        let restored = Library::open(&home).unwrap().session(&chat.id).unwrap().directory.join("workspace");
        assert_eq!(fs::read_to_string(restored.join("mercury.db.notes")).unwrap(), "important", "a nested file with the database's name");
        assert_eq!(fs::read_to_string(home.join("a link to notes.txt")).unwrap(), "notes", "a regular file whose name says link to");
        let journal = hermes_engine::db::open(&home).unwrap().query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0)).unwrap();
        assert_eq!(journal, "wal");
    }

    /// The projection this app writes, naming one folder, as the memory host reads it.
    fn owned_projection(home: &Path, owner: impl AsRef<Path>) {
        let db = rusqlite::Connection::open(home.join("state.db")).unwrap();
        db.execute_batch(&format!("PRAGMA application_id={PROJECTION_APPLICATION_ID}; PRAGMA user_version={PROJECTION_VERSION}; CREATE TABLE projection_owner (home TEXT NOT NULL);")).unwrap();
        db.execute("INSERT INTO projection_owner VALUES (?1)", [owner.as_ref().to_string_lossy()]).unwrap();
    }
    fn claimed(home: &Path) -> String {
        rusqlite::Connection::open(home.join("state.db")).unwrap().query_row("SELECT home FROM projection_owner", [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn a_moved_profile_keeps_its_python_memory_projection() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let named = library.create_profile("work").unwrap();
        owned_projection(&named.path, &named.path);
        library.rename_profile("work", "office").unwrap();
        let moved = library.profile_path("office").unwrap();
        assert_eq!(claimed(&moved), ordinary(&fs::canonicalize(&moved).unwrap()).to_string_lossy());
        let archive = dir.path().join("office.tar.gz");
        library.export_profile("office", &archive).unwrap();
        let target = Library::open(dir.path().join("elsewhere")).unwrap();
        target.import_profile(&archive).unwrap();
        let imported = target.profile_path("office").unwrap();
        assert_eq!(claimed(&imported), ordinary(&fs::canonicalize(&imported).unwrap()).to_string_lossy());
        // A file the app did not make is left for the memory host to refuse.
        let foreign = target.create_profile("foreign").unwrap();
        rusqlite::Connection::open(foreign.path.join("state.db")).unwrap().execute_batch("CREATE TABLE projection_owner (home TEXT NOT NULL); INSERT INTO projection_owner VALUES ('/elsewhere');").unwrap();
        target.rename_profile("foreign", "kept").unwrap();
        assert_eq!(claimed(&target.profile_path("kept").unwrap()), "/elsewhere");
    }

    #[test]
    fn a_rename_interrupted_after_the_move_binds_the_projection_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        let office = library.profile_path("office").unwrap();
        // The folder moved and the process stopped before the projection was bound: the state the
        // old order left when it wrote the owner first and stopped before fs::rename.
        let previous = ordinary(&work.path);
        fs::rename(&work.path, &office).unwrap();
        owned_projection(&office, &previous);
        assert_eq!(claimed(&office), previous.to_string_lossy(), "the projection names the folder that moved away");
        Library::open(&office).unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "the projection follows the folder that exists");
        Library::open(&office).unwrap();
        assert_eq!(listed(&library), ["default", "office"], "one usable profile under the new name");
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "recovery repeats without changing anything");
    }

    #[test]
    fn a_rename_interrupted_before_the_move_binds_the_projection_to_the_old_name() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, dir.path().join("profiles").join("office"));
        assert!(!library.profile_path("office").unwrap().exists(), "the destination the projection names was never created");
        Library::open(&work.path).unwrap();
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy(), "the projection comes back to the folder that exists");
        Library::open(&work.path).unwrap();
        assert_eq!(listed(&library), ["default", "work"]);
        // A rename after the repair still moves the profile and binds the projection.
        library.rename_profile("work", "home").unwrap();
        let home = library.profile_path("home").unwrap();
        assert_eq!(claimed(&home), ordinary(&fs::canonicalize(&home).unwrap()).to_string_lossy());
    }

    #[test]
    fn a_destination_conflict_leaves_both_profiles_bound_to_their_folders() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        let office = library.create_profile("office").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        owned_projection(&office.path, ordinary(&office.path));
        assert_eq!(library.rename_profile("work", "office").unwrap_err().to_string(), "A profile with that name already exists");
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy(), "the refused rename wrote nothing");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the refused rename leaves no record");
        assert_eq!(claimed(&office.path), ordinary(&office.path).to_string_lossy());
        assert_eq!(listed(&library), ["default", "office", "work"]);
        // Neither profile is left asking for a repair.
        Library::open(&work.path).unwrap();
        Library::open(&office.path).unwrap();
        assert_eq!(claimed(&office.path), ordinary(&office.path).to_string_lossy());
    }

    #[test]
    fn a_projection_that_names_another_profile_is_never_rebound() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        // A copy inside this store still names the folder it was copied from, so the host refuses it.
        let copy = library.create_profile("copied").unwrap();
        owned_projection(&copy.path, ordinary(&work.path));
        Library::open(&copy.path).unwrap();
        assert_eq!(claimed(&copy.path), ordinary(&work.path).to_string_lossy());
        // A profile restored from another installation names a folder outside this store.
        let elsewhere = library.create_profile("elsewhere").unwrap();
        owned_projection(&elsewhere.path, dir.path().join("other").join("profiles").join("elsewhere"));
        Library::open(&elsewhere.path).unwrap();
        assert_eq!(claimed(&elsewhere.path), ordinary(&dir.path().join("other").join("profiles").join("elsewhere")).to_string_lossy());
    }

    #[test]
    fn a_projection_naming_no_single_folder_refuses_the_rename_before_the_move() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, &work.path);
        rusqlite::Connection::open(work.path.join("state.db")).unwrap().execute("INSERT INTO projection_owner VALUES ('/second')", []).unwrap();
        assert!(library.rename_profile("work", "office").unwrap_err().to_string().contains("does not name exactly one profile"));
        assert!(work.path.is_dir() && !library.profile_path("office").unwrap().exists(), "the refusal leaves the folder where it was");
        // Opening the profile neither fails on the ambiguity nor clears it behind the host's back.
        Library::open(&work.path).unwrap();
        let rows = rusqlite::Connection::open(work.path.join("state.db")).unwrap().query_row("SELECT count(*) FROM projection_owner", [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn a_damaged_projection_does_not_block_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        fs::write(work.path.join("state.db"), "not a database").unwrap();
        library.rename_profile("work", "office").unwrap();
        assert_eq!(fs::read_to_string(library.profile_path("office").unwrap().join("state.db")).unwrap(), "not a database", "a file the app did not make moves untouched");
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_profile_keeps_its_name_and_its_projection() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let _held = fs::OpenOptions::new().create_new(true).write(true).share_mode(0).open(work.path.join("held.txt")).unwrap();
        assert!(library.rename_profile("work", "office").is_err(), "the move fails while a file inside the folder is held");
        assert!(work.path.is_dir() && !library.profile_path("office").unwrap().exists());
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy(), "nothing was written to the projection before the move");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "a move that never ran leaves no record");
    }

    #[test]
    fn a_cross_registry_import_binds_the_staged_copy_before_publishing_it() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("one")).unwrap();
        let work = source.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let archive = dir.path().join("work.tar.gz");
        source.export_profile("work", &archive).unwrap();
        let target = Library::open(dir.path().join("two")).unwrap();
        // The whole staging phase a real import runs before its commit point: unpacked, validated and
        // bound, with nothing published. A stop here leaves no profile at all.
        let (staging, name) = target.stage_import(&archive).unwrap();
        let published = target.profiles_dir().join(&name);
        assert_eq!(claimed(&staging.path().join(&name)), ordinary(&fs::canonicalize(target.profiles_dir()).unwrap().join("work")).to_string_lossy(), "the staged copy names the destination, not the registry it was exported from");
        assert!(!published.exists(), "nothing is published before its projection is bound");
        // The commit point, exactly as `import_profile` runs it.
        fs::rename(staging.path().join(&name), &published).unwrap();
        drop(staging);
        assert_eq!(claimed(&published), ordinary(&fs::canonicalize(&published).unwrap()).to_string_lossy(), "a stop after the move leaves the import naming its destination");
        Library::open(&published).unwrap();
        assert_eq!(claimed(&published), ordinary(&fs::canonicalize(&published).unwrap()).to_string_lossy(), "reopening the imported profile has nothing to repair");
        // A retry after that stop imports the same archive over the same name.
        fs::remove_dir_all(&published).unwrap();
        assert_eq!(target.import_profile(&archive).unwrap(), "work");
        assert_eq!(claimed(&published), ordinary(&fs::canonicalize(&published).unwrap()).to_string_lossy());
    }

    #[test]
    fn a_created_name_finishes_the_rename_recorded_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let office = library.profile_path("office").unwrap();
        // A rename records where the profile goes before it moves the folder, then binds the
        // projection. The process stops between the two.
        library.record_rename("work", "office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        assert_eq!(claimed(&office), ordinary(&work.path).to_string_lossy(), "the moved folder still names the name it left");
        // The old name is handed to a new profile through the registry before Office is opened.
        library.create_profile("work").unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "reusing the name finishes the committed rename first");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the finished rename leaves no record");
        assert_eq!(listed(&library), ["default", "office", "work"], "the new Work is a profile in its own right");
        assert!(!library.profile_path("work").unwrap().join("state.db").exists(), "the new Work never received the moved projection");
    }

    #[test]
    fn a_rename_stopped_before_binding_is_finished_by_the_next_open() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let office = library.profile_path("office").unwrap();
        library.record_rename("work", "office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        // Opening the destination finishes what the rename recorded, without waiting for the old
        // name to be reused or for another locked change.
        Library::open(&office).unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "the record names this folder, so opening it binds the projection");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the finished rename leaves no record");
    }

    #[test]
    fn a_rename_recorded_but_never_moved_leaves_the_profile_alone() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        // The record is written, then the process stops before `fs::rename`.
        library.record_rename("work", "office").unwrap();
        Library::open(&work.path).unwrap();
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy(), "the folder never moved, so its projection stays");
        // The next locked change resolves the record instead of letting it outlive its move.
        library.rename_profile("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy());
        assert!(!dir.path().join(RENAME_RECORD).exists(), "a finished rename leaves no record");
    }

    #[test]
    fn an_open_never_clears_a_record_that_names_another_profile() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        // A rename in flight has recorded its destination but has not moved the folder yet. Opening
        // the source must not decide the move never landed while that rename may still be running.
        library.record_rename("work", "office").unwrap();
        Library::open(&work.path).unwrap();
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy());
        assert!(dir.path().join(RENAME_RECORD).exists(), "the record outlives an open that cannot judge it");
    }

    #[test]
    fn the_app_and_the_memory_host_compare_ordinary_paths() {
        // The rewrite is idempotent wherever it runs, and every form Windows hands back maps to the
        // path the host compares against.
        let cases = [
            (r"C:\Users\me\profiles\work", r"C:\Users\me\profiles\work"),
            (r"\\?\C:\Users\me\profiles\work", r"C:\Users\me\profiles\work"),
            (r"\\?\C:\", r"C:\"),
            (r"\\?\C:", r"\\?\C:"),
            (r"\\?\C:/Users", r"\\?\C:/Users"),
            (r"\\?\Volume{abc}\profiles", r"\\?\Volume{abc}\profiles"),
            (r"\\?\UNC\server\share\profiles\work", r"\\server\share\profiles\work"),
            (r"\\?\UNC\", r"\\"),
            ("work", "work"),
            ("/home/me/profiles/work", "/home/me/profiles/work"),
        ];
        for (raw, expected) in cases {
            assert_eq!(ordinary(Path::new(raw)), PathBuf::from(expected), "{raw}");
        }
    }

    #[test]
    fn a_projection_with_the_wrong_markers_is_not_app_owned() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        // The app's id, another schema version: not a projection this app may point anywhere.
        rusqlite::Connection::open(work.path.join("state.db")).unwrap().execute_batch(&format!(
            "PRAGMA application_id={PROJECTION_APPLICATION_ID}; PRAGMA user_version={}; CREATE TABLE projection_owner (home TEXT NOT NULL); INSERT INTO projection_owner VALUES ('/elsewhere');",
            PROJECTION_VERSION + 1,
        )).unwrap();
        library.rename_profile("work", "office").unwrap();
        assert_eq!(claimed(&library.profile_path("office").unwrap()), "/elsewhere", "a file with the app's id and another schema version is not bound");
        // The version, another id: likewise left for the host.
        let other = library.create_profile("other").unwrap();
        rusqlite::Connection::open(other.path.join("state.db")).unwrap().execute_batch(&format!(
            "PRAGMA application_id={}; PRAGMA user_version={PROJECTION_VERSION}; CREATE TABLE projection_owner (home TEXT NOT NULL); INSERT INTO projection_owner VALUES ('/elsewhere');",
            PROJECTION_APPLICATION_ID + 1,
        )).unwrap();
        library.rename_profile("other", "kept").unwrap();
        assert_eq!(claimed(&library.profile_path("kept").unwrap()), "/elsewhere", "a file with the version and another id is not bound");
    }

    #[test]
    fn clearing_a_rename_record_that_cannot_be_removed_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // Nothing to clear is not an error, so a finished rename can be opened again.
        clear_rename_record(dir.path()).unwrap();
        // A record that cannot be removed is reported instead of being swallowed as "already gone".
        fs::create_dir(dir.path().join(RENAME_RECORD)).unwrap();
        assert!(clear_rename_record(dir.path()).is_err(), "a record that cannot be removed is an error");
    }

    #[test]
    fn a_record_that_names_no_valid_profile_is_dropped_without_binding() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let office = library.create_profile("office").unwrap();
        owned_projection(&office.path, dir.path().join("elsewhere").join("profiles").join("office"));
        // A record this app never writes (a damaged or hand-edited file) must not drive a binding.
        fs::write(dir.path().join(RENAME_RECORD), r#"{"from":"../work","to":"office"}"#).unwrap();
        finish_recorded_rename(dir.path(), |_| true).unwrap();
        assert_eq!(claimed(&office.path), ordinary(&dir.path().join("elsewhere").join("profiles").join("office")).to_string_lossy(), "an invalid record binds nothing");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "an invalid record is dropped");
    }

    #[test]
    fn a_copy_whose_source_was_deleted_is_not_rebound_when_its_name_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let copy = library.create_profile("copied").unwrap();
        owned_projection(&copy.path, ordinary(&work.path));
        fs::remove_dir_all(&work.path).unwrap();
        // No rename recorded this move, so the reused name says nothing about the copy.
        library.create_profile("work").unwrap();
        Library::open(&copy.path).unwrap();
        assert_eq!(claimed(&copy.path), ordinary(&work.path).to_string_lossy(), "only a recorded rename, never a reused name on its own, rebinds a projection");
    }

    #[test]
    fn an_open_leaves_the_record_of_a_rename_that_replaced_the_one_it_judged() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        // Office moved off `work` and stopped before binding, so opening Office has a record to finish:
        // this is the record that opener reads before it reaches the registry lock.
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        library.record_rename("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        let judged = RenameRecord { from: "work".into(), to: "office".into() };
        // A locked mutation finishes that repair and then starts `studio` -> `lab`, which stops after
        // its move: the shared record now names Lab, and nothing else explains the move.
        finish_recorded_rename(dir.path(), |_| true).unwrap();
        let studio = library.create_profile("studio").unwrap();
        owned_projection(&studio.path, ordinary(&studio.path));
        library.record_rename("studio", "lab").unwrap();
        let lab = library.profile_path("lab").unwrap();
        fs::rename(&studio.path, &lab).unwrap();
        assert_eq!(claimed(&lab), ordinary(&studio.path).to_string_lossy(), "the moved folder still names the name it left");
        // The older opener now clears what it judged, which is no longer there.
        clear_judged_rename_record(dir.path(), &judged).unwrap();
        assert!(dir.path().join(RENAME_RECORD).is_file(), "an older recovery never removes a newer rename's record");
        // Reusing Studio finishes the newer rename, so Lab's projection follows the folder that exists.
        library.create_profile("studio").unwrap();
        assert_eq!(claimed(&lab), ordinary(&fs::canonicalize(&lab).unwrap()).to_string_lossy(), "the newer repair survived the older opener");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the finished rename leaves no record");
        Library::open(&lab).unwrap();
        assert_eq!(claimed(&lab), ordinary(&fs::canonicalize(&lab).unwrap()).to_string_lossy(), "Lab stays usable");
    }

    #[test]
    fn an_open_locks_only_when_it_has_something_to_repair() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        fs::remove_file(dir.path().join("profiles.lock")).unwrap();
        // A healthy profile opens without the registry lock, so no lock file appears.
        Library::open(&work.path).unwrap();
        assert!(!dir.path().join("profiles.lock").exists(), "a healthy open takes no lock");
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy());
        // A record to finish makes the same open take it.
        library.record_rename("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        assert!(!dir.path().join("profiles.lock").exists());
        Library::open(&office).unwrap();
        assert!(dir.path().join("profiles.lock").exists(), "an open with a record to finish holds the registry lock");
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy());
        // A profile with no projection at all has nothing to repair either.
        let bare = library.create_profile("bare").unwrap().path;
        fs::remove_file(dir.path().join("profiles.lock")).unwrap();
        Library::open(&bare).unwrap();
        assert!(!dir.path().join("profiles.lock").exists(), "a profile with no projection takes no lock");
        // A lock that is not a regular file is refused, not opened.
        let hostile = tempfile::tempdir().unwrap();
        fs::create_dir(hostile.path().join("profiles.lock")).unwrap();
        let error = Library::open(hostile.path()).unwrap().lock_profiles().unwrap_err();
        assert_eq!(error.to_string(), "Profile lock must be a regular file");
    }

    #[test]
    fn a_cleanup_keeps_a_record_for_the_same_source_and_another_destination() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        library.create_profile("work").unwrap();
        // The record a pass read was `work` -> `office`; the file now reads `work` -> `home`, another
        // rename of the same profile, so it is a different record and must survive.
        write_rename_record(dir.path(), "work", "office").unwrap();
        let judged = RenameRecord { from: "work".into(), to: "office".into() };
        write_rename_record(dir.path(), "work", "home").unwrap();
        clear_judged_rename_record(dir.path(), &judged).unwrap();
        assert!(dir.path().join(RENAME_RECORD).is_file(), "another destination is another record");
        // The record this pass read is the one it clears.
        let judged = RenameRecord { from: "work".into(), to: "home".into() };
        clear_judged_rename_record(dir.path(), &judged).unwrap();
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the record that was read is cleared");
    }

    #[test]
    fn an_open_handed_the_registry_lock_takes_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        library.record_rename("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        fs::remove_file(dir.path().join("profiles.lock")).unwrap();
        // An export hands the registry lock it holds to the open it makes, so the recovery uses that
        // lock and takes no second one: an open never waits for a lock its own caller holds.
        let held = tempfile::tempfile().unwrap();
        Library::open_holding(&office, Some(&held)).unwrap();
        assert!(!dir.path().join("profiles.lock").exists(), "an open handed a lock takes none");
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "the recovery still binds the projection");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the finished rename leaves no record");
    }

    #[test]
    fn an_open_clears_a_record_left_after_its_bind() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        library.record_rename("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        // The move ran and the projection was bound, then the process stopped before the record went.
        bind_projection(&office).unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy());
        assert!(dir.path().join(RENAME_RECORD).is_file(), "the record outlived its bind");
        // Nothing is left to bind, but the record still has to go: a later rename must not inherit it.
        Library::open(&office).unwrap();
        assert!(!dir.path().join(RENAME_RECORD).exists(), "an open clears the record of a bind that already ran");
    }
}
