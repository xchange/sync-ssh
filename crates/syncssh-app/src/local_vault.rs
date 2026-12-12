//! A local pointer to the active encrypted vault; never included in cloud backups.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use syncssh_core::{VaultData, VaultStore};

#[derive(Serialize, Deserialize)]
struct Location {
    path: PathBuf,
}

const RESERVED: &[&str] = &[
    "vault-location.json",
    "preferences.json",
    "known_hosts.json",
];

// Resolve aliases in the existing prefix, including when the destination or
// a remembered external volume is currently absent. Never create directories here.
fn normalized(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(mut base) => {
                if ancestor != path {
                    base.push(path.strip_prefix(ancestor)?);
                }
                return Ok(base);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A remembered Windows drive may have been disconnected.
                if ancestor.parent().is_none() && ancestor.has_root() {
                    return Ok(path);
                }
                ensure!(
                    ancestor.file_name().is_some() && fs::symlink_metadata(ancestor).is_err(),
                    "无法解析凭据库路径，请检查链接或路径中的上级目录"
                );
            }
            Err(error) => return Err(error).context("无法确认凭据库文件位置"),
        }
    }
    anyhow::bail!("无法确认凭据库文件位置")
}

fn same_location(a: &Path, b: &Path) -> bool {
    a == b
        || (cfg!(any(target_os = "windows", target_os = "macos"))
            && a.as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(b.as_os_str().as_encoded_bytes()))
}

pub fn is_recovery(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("previous"))
}

fn validate_location(directory: &Path, path: &Path) -> Result<PathBuf> {
    let settings = normalized(directory)?;
    let target = normalized(path)?;
    ensure!(
        !is_recovery(path) && !is_recovery(&target),
        "恢复副本不能作为活动凭据库，请恢复到新文件"
    );
    ensure!(
        !target
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock")),
        "不能使用锁文件作为凭据库"
    );
    let original = std::path::absolute(path)?;
    let directory = std::path::absolute(directory)?;
    for name in RESERVED {
        let reserved = settings.join(name);
        ensure!(
            !same_location(&target, &reserved)
                && !same_location(&original, &directory.join(name))
                && !fs::canonicalize(&reserved)
                    .is_ok_and(|resolved| same_location(&target, &resolved)),
            "此位置由 SyncSSH 配置文件使用，请另选凭据库文件"
        );
    }
    Ok(target)
}

pub fn load(directory: &Path) -> Result<VaultStore> {
    let file = match fs::File::open(directory.join("vault-location.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let path = validate_location(directory, &directory.join("credentials.vault"))?;
            // If a primary vanished but its previous version remains, offer
            // recovery rather than overwriting that version on a later save.
            return Ok(
                if path.exists() || VaultStore::new(&path).previous_path().exists() {
                    VaultStore::open_existing(path)
                } else {
                    VaultStore::create_new(path)
                },
            );
        }
        Err(error) => return Err(error).context("无法读取凭据库位置配置"),
    };
    let mut bytes = Vec::new();
    file.take(16 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 16 * 1024, "凭据库位置配置过大");
    let location: Location = serde_json::from_slice(&bytes).context("凭据库位置配置无效")?;
    ensure!(location.path.is_absolute(), "凭据库位置必须为绝对路径");
    Ok(VaultStore::open_existing(validate_location(
        directory,
        &location.path,
    )?))
}

/// Called by the UI only after confirming the originating vault session is still active.
pub fn remember(directory: &Path, store: &VaultStore) -> Result<()> {
    let path = validate_location(directory, store.path())?;
    ensure!(path.is_file(), "凭据库文件不可用，未切换位置");
    fs::create_dir_all(directory)?;
    let mut pending = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut pending, &Location { path })?;
    pending.write_all(b"\n")?;
    pending.as_file().sync_all()?;
    pending
        .persist(directory.join("vault-location.json"))
        .context("无法保存凭据库位置；原文件与原位置配置已保留")?;
    Ok(())
}

pub fn relocate(
    source: &VaultStore,
    password: &str,
    target: &Path,
    directory: &Path,
) -> Result<VaultStore> {
    let target = validate_new_location(source.path(), target, directory)?;
    let bytes = source.encrypted_blob()?;
    let mut store = VaultStore::create_new(target);
    store.import_encrypted(password, &bytes)?;
    source.observe()?;
    store.require_existing();
    Ok(store)
}

pub fn open_verified(
    current: &Path,
    target: &Path,
    expected: &[u8],
    password: &str,
    directory: &Path,
) -> Result<(VaultStore, VaultData)> {
    let target = validate_location(directory, target)?;
    let current = normalized(current).or_else(|_| std::path::absolute(current))?;
    ensure!(
        same_location(&target, &current)
            || !same_location(
                &VaultStore::new(&current).previous_path(),
                &VaultStore::new(&target).previous_path()
            ),
        "所选文件与当前凭据库共用恢复副本路径，请先将文件另存为不同名称"
    );
    let store = VaultStore::open_existing(target);
    let data = store.unlock_matching(password, expected)?;
    Ok((store, data))
}

/// A missing selected vault may be an unmounted drive. Restoring elsewhere must
/// never recreate its path or supersede either vault's recovery file.
fn validate_new_location(current: &Path, target: &Path, directory: &Path) -> Result<PathBuf> {
    ensure!(target.is_absolute(), "请选择绝对文件路径");
    let target = validate_location(directory, target)?;
    let current = normalized(current).or_else(|_| std::path::absolute(current))?;
    let previous = VaultStore::new(&target).previous_path();
    ensure!(
        !same_location(&current, &target)
            && !same_location(&VaultStore::new(&current).previous_path(), &previous),
        "请选择与当前凭据库及恢复副本不冲突的新文件"
    );
    ensure!(
        !target.try_exists().context("无法检查目标文件")?
            && !previous.try_exists().context("无法检查恢复副本")?,
        "目标文件或同名恢复副本已存在，请另选文件，原文件未被覆盖"
    );
    Ok(target)
}

pub fn check_new_target(current: &Path, target: &Path, directory: &Path) -> Result<PathBuf> {
    let path = validate_new_location(current, target, directory)?;
    ensure!(
        path.parent().is_some_and(Path::is_dir),
        "目标目录不可用，请选择已有目录"
    );
    Ok(path)
}

pub fn restore_new(
    current: &Path,
    target: &Path,
    bytes: &[u8],
    password: &str,
    directory: &Path,
) -> Result<(VaultStore, VaultData)> {
    let target = check_new_target(current, target, directory)?;
    let mut store = VaultStore::create_new(target);
    let data = store.import_encrypted(password, bytes)?;
    store.require_existing();
    Ok((store, data))
}

#[cfg(test)]
mod tests {
    use super::{
        check_new_target, load, open_verified, relocate, remember, restore_new, validate_location,
        RESERVED,
    };
    use syncssh_core::{VaultData, VaultStore};
    const PASSWORD: &str = "temporary ASCII test password";

    #[test]
    fn an_orphaned_default_recovery_file_does_not_allow_a_silent_fresh_start() {
        let temp = tempfile::tempdir().unwrap();
        let store = load(temp.path()).unwrap();
        assert!(store.can_create());
        std::fs::write(store.previous_path(), b"orphan").unwrap();
        let loaded = load(temp.path()).unwrap();
        assert!(!loaded.can_create());
        assert!(!loaded.exists());
    }

    #[test]
    fn reserved_files_and_conflicting_recovery_names_are_never_vault_targets() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let current = dir.join("current.vault");
        for name in RESERVED {
            let path = dir.join(name);
            assert!(check_new_target(&current, &path, dir).is_err());
            std::fs::write(&path, b"existing metadata").unwrap();
            assert!(validate_location(dir, &path).is_err());
            assert!(remember(dir, &VaultStore::open_existing(&path)).is_err());
            assert_eq!(std::fs::read(path).unwrap(), b"existing metadata");
        }
        for name in [
            "current.vault",
            "current.bin",
            "current.vault.previous",
            "another.vault.previous",
            "current.vault.lock",
        ] {
            assert!(
                check_new_target(&current, &dir.join(name), dir).is_err(),
                "{name}"
            );
        }
        std::fs::write(dir.join("other.vault.previous"), b"orphaned recovery").unwrap();
        assert!(check_new_target(&current, &dir.join("other.vault"), dir).is_err());
        assert!(check_new_target(&current, &dir.join("new.vault"), dir).is_ok());
        let bad_pointer = serde_json::to_vec(&super::Location {
            path: dir.join("preferences.json"),
        })
        .unwrap();
        std::fs::write(dir.join("vault-location.json"), bad_pointer).unwrap();
        assert!(load(dir).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn aliases_cannot_hide_reserved_or_recovery_paths() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("settings");
        std::fs::create_dir(&dir).unwrap();
        let alias = temp.path().join("alias");
        symlink(&dir, &alias).unwrap();
        let current = dir.join("current.vault");
        for name in RESERVED {
            assert!(check_new_target(&current, &alias.join(name), &dir).is_err());
        }
        for name in ["preferences.json", "current.vault.previous"] {
            let target = dir.join(name);
            let link = temp.path().join(format!("{name}.vault"));
            std::fs::write(&target, b"metadata").unwrap();
            symlink(&target, &link).unwrap();
            assert!(validate_location(&dir, &link).is_err());
        }
        let dangling = dir.join("dangling.vault");
        symlink(dir.join("missing.vault"), &dangling).unwrap();
        assert!(check_new_target(&current, &dangling, &dir).is_err());
    }

    #[test]
    fn relocating_preserves_ciphertext_and_persists_a_continuously_updated_location() {
        let temp = tempfile::tempdir().unwrap();
        let settings = temp.path().join("settings");
        let original = VaultStore::create_new(settings.join("credentials.vault"));
        original.save(PASSWORD, &VaultData::default()).unwrap();
        remember(&settings, &original).unwrap();
        let bytes = original.encrypted_blob().unwrap();
        let destination = temp.path().join("any-sync-folder/credentials.vault");
        let moved = relocate(&original, PASSWORD, &destination, &settings).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        assert_eq!(std::fs::read(original.path()).unwrap(), bytes);
        assert!(!moved.can_create());
        assert_eq!(
            load(&settings).unwrap().path(),
            std::fs::canonicalize(original.path()).unwrap()
        );
        remember(&settings, &moved).unwrap();
        let loaded = load(&settings).unwrap();
        assert_eq!(loaded.path(), std::fs::canonicalize(&destination).unwrap());
        let mut data = loaded.unlock(PASSWORD).unwrap();
        data.effects_enabled = false;
        loaded.save(PASSWORD, &data).unwrap();
        assert_eq!(
            VaultStore::open_existing(&destination)
                .unlock(PASSWORD)
                .unwrap(),
            data
        );
        assert_eq!(std::fs::read(original.path()).unwrap(), bytes);
    }

    #[test]
    fn wrong_password_changed_preview_or_existing_destination_keep_original_location() {
        let temp = tempfile::tempdir().unwrap();
        let original = load(temp.path()).unwrap();
        original.save(PASSWORD, &VaultData::default()).unwrap();
        remember(temp.path(), &original).unwrap();
        let config = std::fs::read(temp.path().join("vault-location.json")).unwrap();
        let other = VaultStore::create_new(temp.path().join("other.vault"));
        other.save(PASSWORD, &VaultData::default()).unwrap();
        let preview = other.encrypted_blob().unwrap();
        assert!(open_verified(
            original.path(),
            other.path(),
            &preview,
            "wrong password",
            temp.path()
        )
        .is_err());
        assert!(relocate(&original, PASSWORD, other.path(), temp.path()).is_err());
        let changed = VaultData {
            effects_enabled: false,
            ..Default::default()
        };
        other.save(PASSWORD, &changed).unwrap();
        assert!(open_verified(
            original.path(),
            other.path(),
            &preview,
            PASSWORD,
            temp.path()
        )
        .is_err());
        assert_eq!(
            std::fs::read(temp.path().join("vault-location.json")).unwrap(),
            config
        );
        let current = other.encrypted_blob().unwrap();
        let (opened, data) = open_verified(
            original.path(),
            other.path(),
            &current,
            PASSWORD,
            temp.path(),
        )
        .unwrap();
        assert_eq!(data, changed);
        assert_eq!(std::fs::read(other.path()).unwrap(), current);
        assert_eq!(
            std::fs::read(temp.path().join("vault-location.json")).unwrap(),
            config
        );
        remember(temp.path(), &opened).unwrap();
        assert_eq!(
            load(temp.path()).unwrap().path(),
            std::fs::canonicalize(opened.path()).unwrap()
        );
    }

    #[test]
    fn missing_selected_files_and_stale_sources_cannot_produce_empty_replacements() {
        let temp = tempfile::tempdir().unwrap();
        let settings = temp.path().join("settings");
        let source = VaultStore::create_new(temp.path().join("sync/credentials.vault"));
        source.save(PASSWORD, &VaultData::default()).unwrap();
        remember(&settings, &source).unwrap();
        let other = VaultStore::open_existing(source.path());
        other.unlock(PASSWORD).unwrap();
        other.save(PASSWORD, &VaultData::default()).unwrap();
        let target = temp.path().join("new.vault");
        assert!(relocate(&source, PASSWORD, &target, &settings).is_err());
        assert!(!target.exists());
        std::fs::remove_file(source.path()).unwrap();
        let selected = load(&settings).unwrap();
        assert!(!selected.can_create());
        assert!(selected.save(PASSWORD, &VaultData::default()).is_err());
        assert!(!selected.path().exists());
    }

    #[test]
    fn missing_selected_vault_can_be_restored_elsewhere_only_after_verification() {
        let temp = tempfile::tempdir().unwrap();
        let settings = temp.path().join("settings");
        let selected = VaultStore::create_new(temp.path().join("missing/credentials.vault"));
        let original = VaultData {
            effects_enabled: false,
            ..Default::default()
        };
        selected.save(PASSWORD, &original).unwrap();
        remember(&settings, &selected).unwrap();
        let bytes = selected.encrypted_blob().unwrap();
        std::fs::rename(temp.path().join("missing"), temp.path().join("unmounted")).unwrap();
        let selected = load(&settings).unwrap();
        assert!(selected.observe().is_err());
        let target = temp.path().join("new.vault");
        let restore = |target: &std::path::Path, password| {
            restore_new(selected.path(), target, &bytes, password, &settings)
        };
        assert!(restore(selected.path(), PASSWORD).is_err());
        assert!(restore(&target, "incorrect password").is_err());
        assert!(!target.exists());
        let other = temp.path().join("taken.vault");
        std::fs::write(&other, b"untouched").unwrap();
        assert!(restore(&other, PASSWORD).is_err());
        assert_eq!(std::fs::read(other).unwrap(), b"untouched");
        assert_eq!(load(&settings).unwrap().path(), selected.path());
        let (new_store, restored) = restore(&target, PASSWORD).unwrap();
        assert_eq!(restored, original);
        assert_eq!(new_store.encrypted_blob().unwrap(), bytes);
        assert_eq!(load(&settings).unwrap().path(), selected.path());
        remember(&settings, &new_store).unwrap();
        assert_eq!(load(&settings).unwrap().unlock(PASSWORD).unwrap(), original);
        assert!(!selected.path().parent().unwrap().exists());
    }
}
