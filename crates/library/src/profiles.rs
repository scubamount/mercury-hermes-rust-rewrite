//! Profiles (app/profiles): each one is its own Hermes — own keys, memory,
//! sessions and settings — living at `<root>/profiles/<name>`. The default
//! profile is the library root itself. Bots are profiles too (Bot Mode), so
//! they are listed, but renamed and deleted from the Bots page.
use crate::Library;
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use std::{fs, io::Write, path::{Path, PathBuf}, process::Command};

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

fn describe(name: &str, path: &Path, is_default: bool, is_bot: bool) -> Profile {
    let prefs: serde_json::Value = fs::read(path.join("desktop-preferences.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let skill_count = hermes_engine::skill_catalog::status(path).map(|s| s.installed.difference(&s.disabled).count()).unwrap_or(0);
    let sessions = crate::session_count(path);
    Profile { name: name.into(), path: path.into(), is_default, is_bot, model: prefs["model"].as_str().unwrap_or_default().into(), skill_count, sessions }
}

fn write_profile_soul(profile: &Path, text: &str) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(profile)?;
    file.write_all(text.as_bytes())?;
    file.persist(profile.join("SOUL.md"))?;
    Ok(())
}

/// A profile's chat database inside its archive.
const EXPORTED_DATABASE: &str = "mercury-export.db";
/// `_APPLICATION_ID` and `_SCHEMA_VERSION` of the projection in python-host's compat.py.
const PROJECTION_APPLICATION_ID: i64 = 0x4852_5048;
const PROJECTION_VERSION: i64 = 1;

impl Library {
    /// The library that holds every profile. A named profile's home is `<root>/profiles/<name>`;
    /// its own folder holds no other profiles, so listing or creating them there would make a
    /// nested registry.
    pub fn registry(&self) -> Result<Library> {
        if name_for_home(self.root()) == "default" {
            return Ok(self.clone());
        }
        let root = self.root().parent().and_then(Path::parent).context("A profile folder has no registry")?;
        Library::open(root)
    }
    fn profiles_dir(&self) -> PathBuf { self.root().join("profiles") }
    fn open_profiles_lock(&self) -> Result<fs::File> {
        let path = self.root().join("profiles.lock");
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            ensure!(metadata.file_type().is_file(), "Profile lock must be a regular file");
        }
        Ok(fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?)
    }
    pub(crate) fn lock_profiles(&self) -> Result<fs::File> {
        let lock = self.open_profiles_lock()?;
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
        self.create_profile_with_soul(name, None)
    }

    /// Create a named profile, publishing it only after writing any initial instructions.
    pub fn create_profile_with_soul(&self, name: &str, soul: Option<&str>) -> Result<Profile> {
        let _lock = self.lock_profiles()?;
        let path = self.profile_path(name)?;
        ensure!(!self.bots()?.iter().any(|bot| bot.name == name), "A bot with that name already exists");
        ensure!(name != "default" && !path.exists(), "A profile with that name already exists");
        let store = self.ensure_profiles_dir()?;
        if let Some(text) = soul {
            // A staging name isn't a valid profile name and won't appear in the registry list.
            let staging = tempfile::Builder::new().prefix(".create-").tempdir_in(store)?;
            let staged = staging.path().join(name);
            fs::create_dir(&staged)?;
            write_profile_soul(&staged, text)?;
            fs::rename(&staged, &path).context("Could not add the profile")?;
        } else {
            fs::create_dir(&path).context("A profile with that name already exists")?;
        }
        Ok(describe(name, &path, false, false))
    }
    pub fn rename_profile(&self, from: &str, to: &str) -> Result<()> {
        let _lock = self.lock_profiles()?;
        ensure!(from != "default", "The default profile can't be renamed");
        ensure!(!self.bots()?.iter().any(|b| b.name == from), "Rename bots from the Bots page");
        let (a, b) = (self.profile_path(from)?, self.profile_path(to)?);
        ensure!(a.is_dir(), "No such profile");
        ensure!(!b.exists(), "A profile with that name already exists");
        let previous = rebind_projection(&a, &b)?;
        if let Err(error) = fs::rename(&a, &b) {
            if let Some(previous) = previous { let _ = set_projection_owner(&a, &previous); }
            return Err(error.into());
        }
        Ok(())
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
        let _lock = if name == "default" {
            None
        } else {
            // An export can hold the registry lock for a long time; the desktop saves synchronously.
            let lock = self.open_profiles_lock()?;
            match FileExt::try_lock_exclusive(&lock) {
                Ok(()) => {}
                Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                    bail!("Profiles are busy; try saving SOUL.md again");
                }
                Err(error) => return Err(error.into()),
            }
            let store = path.parent().expect("a named profile has a store directory");
            ensure!(fs::symlink_metadata(store)?.file_type().is_dir(), "Profiles must be stored in a regular directory");
            ensure!(fs::symlink_metadata(&path).context("No such profile")?.file_type().is_dir(), "The profile must be a regular directory");
            Some(lock)
        };
        write_profile_soul(&path, text)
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
        let archive = Library::open(&profile)?.holding_catalog(|| {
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
                if !entry.to_string_lossy().starts_with(hermes_engine::db::FILE) {
                    members.push(Path::new(name).join(entry));
                }
            }
            if members.is_empty() { members.push(PathBuf::from(name)); }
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
        let profile = self.profiles_dir().join(name);
        rebind_projection(&unpacked, &profile)?;
        fs::rename(&unpacked, &profile).context("Could not add the imported profile")?;
        Ok(name.to_string())
    }
}

/// The Python memory host's session projection (`state.db`) records the profile folder it belongs
/// to and refuses to open anywhere else. When a profile moves from `from` to `to`, a projection
/// this app made is pointed at the new folder; any other file there is left for the host to refuse.
/// Returns the folder it named before.
fn rebind_projection(from: &Path, to: &Path) -> Result<Option<String>> {
    let path = from.join("state.db");
    if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) { return Ok(None) }
    let db = rusqlite::Connection::open(&path).context("Could not read the memory session projection")?;
    let owned = db.query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0))? == PROJECTION_APPLICATION_ID
        && db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? == PROJECTION_VERSION;
    let owners: Vec<String> = if owned {
        db.prepare("SELECT home FROM projection_owner")
            .and_then(|mut rows| rows.query_map([], |row| row.get(0))?.collect())
            .unwrap_or_default()
    } else { Vec::new() };
    let [previous] = owners.as_slice() else { return Ok(None) };
    let previous = previous.clone();
    drop(db);
    // The host compares against the profile's canonical folder; `to` exists once moved, so its
    // parent is resolved instead.
    let parent = to.parent().context("Invalid profile folder")?;
    let home = fs::canonicalize(parent)?.join(to.file_name().context("Invalid profile folder")?);
    set_projection_owner(from, &home.to_string_lossy())?;
    Ok(Some(previous))
}

fn set_projection_owner(profile: &Path, home: &str) -> Result<()> {
    let db = rusqlite::Connection::open(profile.join("state.db")).context("Could not update the memory session projection")?;
    db.execute("UPDATE projection_owner SET home = ?1", [home]).context("Could not update the memory session projection")?;
    Ok(())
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

    #[test]
    fn creating_a_profile_writes_initial_soul_without_overwriting_a_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let initial = "Préparer les notes.\n";
        let work = library.create_profile_with_soul("work", Some(initial)).unwrap();
        assert_eq!(fs::read_to_string(work.path.join("SOUL.md")).unwrap(), initial);

        let notes = work.path.join("notes.md");
        fs::write(&notes, "Keep these notes.").unwrap();
        assert!(library.create_profile_with_soul("work", Some("Replacement.")).is_err());
        assert_eq!(library.profile_soul("work").unwrap(), initial);
        assert_eq!(fs::read_to_string(notes).unwrap(), "Keep these notes.");

        let empty = library.create_profile_with_soul("empty", Some("")).unwrap();
        assert_eq!(fs::read_to_string(empty.path.join("SOUL.md")).unwrap(), "");
        let plain = library.create_profile("plain").unwrap();
        assert!(!plain.path.join("SOUL.md").try_exists().unwrap());
    }

    #[test]
    fn soul_saves_replace_named_and_default_text_at_a_custom_root() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("custom-library")).unwrap();
        let work = library.create_profile("work").unwrap().path;
        let notes = work.join("notes.md");
        fs::write(&notes, "Keep these notes.").unwrap();

        library.set_profile_soul("default", "Default instructions.").unwrap();
        library.set_profile_soul("work", "Instructions for work.").unwrap();
        library.set_profile_soul("work", "Réviser.\n").unwrap();
        assert_eq!(library.profile_soul("work").unwrap(), "Réviser.\n");
        assert_eq!(library.profile_soul("default").unwrap(), "Default instructions.");

        library.set_profile_soul("default", "你好。\n").unwrap();
        assert_eq!(library.profile_soul("default").unwrap(), "你好。\n");
        assert_eq!(library.profile_soul("work").unwrap(), "Réviser.\n");
        assert_eq!(fs::read_to_string(notes).unwrap(), "Keep these notes.");
    }

    #[test]
    fn a_stale_soul_selection_does_not_recreate_a_renamed_or_deleted_profile() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap().path;
        library.set_profile_soul("default", "Default instructions.").unwrap();
        library.set_profile_soul("work", "Instructions for work.").unwrap();
        fs::write(work.join("notes.md"), "Keep these notes.").unwrap();

        library.rename_profile("work", "office").unwrap();
        assert!(library.set_profile_soul("work", "Stale edit.").is_err());
        assert!(!work.try_exists().unwrap());
        assert_eq!(library.profile_soul("office").unwrap(), "Instructions for work.");
        let office = library.profile_path("office").unwrap();
        assert_eq!(fs::read_to_string(office.join("notes.md")).unwrap(), "Keep these notes.");

        library.delete_profile("office").unwrap();
        assert!(library.set_profile_soul("office", "Stale edit.").is_err());
        assert!(!office.try_exists().unwrap());
        assert_eq!(library.profile_soul("default").unwrap(), "Default instructions.");
    }

    #[test]
    fn a_busy_profile_registry_defers_named_soul_saves_without_blocking_default() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        library.create_profile("work").unwrap();
        library.set_profile_soul("work", "Original instructions.").unwrap();

        let (default, named) = std::thread::scope(|scope| {
            let lock = library.lock_profiles().unwrap();
            let (send, receive) = std::sync::mpsc::channel();
            let library = &library;
            scope.spawn(move || {
                let default = library.set_profile_soul("default", "Default instructions.");
                let named = library.set_profile_soul("work", "Updated instructions.");
                send.send((default, named)).unwrap();
            });
            let result = receive.recv_timeout(std::time::Duration::from_secs(2));
            drop(lock);
            result.expect("both saves must return while the registry is locked")
        });
        default.unwrap();
        assert!(named.unwrap_err().to_string().contains("try saving SOUL.md again"));
        assert_eq!(library.profile_soul("default").unwrap(), "Default instructions.");
        assert_eq!(library.profile_soul("work").unwrap(), "Original instructions.");

        library.set_profile_soul("work", "Updated instructions.").unwrap();
        assert_eq!(library.profile_soul("work").unwrap(), "Updated instructions.");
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

    #[test]
    fn a_moved_profile_keeps_its_python_memory_projection() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let named = library.create_profile("work").unwrap();
        let projection = |home: &Path| rusqlite::Connection::open(home.join("state.db")).unwrap();
        let db = projection(&named.path);
        db.execute_batch(&format!("PRAGMA application_id={PROJECTION_APPLICATION_ID}; PRAGMA user_version={PROJECTION_VERSION}; CREATE TABLE projection_owner (home TEXT NOT NULL);")).unwrap();
        db.execute("INSERT INTO projection_owner VALUES (?1)", [fs::canonicalize(&named.path).unwrap().to_string_lossy()]).unwrap();
        drop(db);
        let owner = |home: &Path| projection(home).query_row("SELECT home FROM projection_owner", [], |row| row.get::<_, String>(0)).unwrap();
        library.rename_profile("work", "office").unwrap();
        let moved = library.profile_path("office").unwrap();
        assert_eq!(owner(&moved), fs::canonicalize(&moved).unwrap().to_string_lossy());
        let archive = dir.path().join("office.tar.gz");
        library.export_profile("office", &archive).unwrap();
        let target = Library::open(dir.path().join("elsewhere")).unwrap();
        target.import_profile(&archive).unwrap();
        let imported = target.profile_path("office").unwrap();
        assert_eq!(owner(&imported), fs::canonicalize(&imported).unwrap().to_string_lossy());
        // A file the app did not make is left for the memory host to refuse.
        let foreign = target.create_profile("foreign").unwrap();
        projection(&foreign.path).execute_batch("CREATE TABLE projection_owner (home TEXT NOT NULL); INSERT INTO projection_owner VALUES ('/elsewhere');").unwrap();
        target.rename_profile("foreign", "kept").unwrap();
        assert_eq!(owner(&target.profile_path("kept").unwrap()), "/elsewhere");
    }
}
