use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path};
use std::sync::Arc;

use ring::rand::SecureRandom as _;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use rustls::sign::CertifiedKey;
use zeroize::Zeroizing;

const ED25519_PKCS8: &[u8; 16] =
    b"\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20";
const MAX_FILE: usize = 4096;
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub fn public_key(value: &str) -> io::Result<Vec<u8>> {
    super::policy::public_key(value).ok_or_else(invalid)
}

fn invalid() -> io::Error {
    io::Error::other("invalid runner edge key")
}

fn unsafe_file() -> io::Error {
    io::Error::other("runner edge storage must be an owned private directory and single-link file")
}

// Open every ancestor relative to the previous handle. Bootstrap may create
// missing components, but must never create anything through a symlink.
fn walk(path: &Path, create: bool) -> io::Result<(File, &OsStr)> {
    let name = path.file_name().ok_or_else(unsafe_file)?;
    let mut dir = File::from(fs::open(
        if path.is_absolute() { "/" } else { "." },
        DIR,
        Mode::empty(),
    )?);
    for component in path.parent().ok_or_else(unsafe_file)?.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                let open = || fs::openat(&dir, name, DIR, Mode::empty());
                dir = match open() {
                    Err(rustix::io::Errno::NOENT) if create => {
                        match fs::mkdirat(&dir, name, Mode::RWXU) {
                            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                            Err(error) => return Err(error.into()),
                        }
                        open()?
                    }
                    result => result?,
                }
                .into();
            }
            _ => return Err(unsafe_file()),
        }
    }
    Ok((dir, name))
}

pub(super) fn existing_file(path: &Path) -> io::Result<Option<Stat>> {
    let stat = walk(path, false)
        .and_then(|(dir, name)| Ok(fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?));
    match stat {
        Ok(s) if FileType::from_raw_mode(s.st_mode) == FileType::RegularFile => Ok(Some(s)),
        Ok(_) => Err(unsafe_file()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn parent(path: &Path, create: bool) -> io::Result<(File, &OsStr)> {
    let (dir, name) = walk(path, create)?;
    let stat = fs::fstat(&dir)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
        return Err(unsafe_file());
    }
    Ok((dir, name))
}

fn check_file(stat: &Stat) -> io::Result<()> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || !matches!(stat.st_mode & 0o7777, 0o400 | 0o600)
        || stat.st_nlink != 1
    {
        return Err(unsafe_file());
    }
    Ok(())
}

pub(super) fn read(path: &Path) -> io::Result<Zeroizing<Vec<u8>>> {
    let (dir, name) = parent(path, false)?;
    let before = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    check_file(&before)?;
    let file = File::from(fs::openat(
        &dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let after = fs::fstat(&file)?;
    check_file(&after)?;
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino) {
        return Err(unsafe_file());
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_FILE + 1));
    file.take((MAX_FILE + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE {
        return Err(io::Error::other("runner edge file exceeds its size limit"));
    }
    Ok(bytes)
}

pub(super) fn load(path: &Path) -> io::Result<Arc<CertifiedKey>> {
    let bytes = read(path)?;
    certified(&bytes).map(Arc::new)
}

fn certified(bytes: &[u8]) -> io::Result<CertifiedKey> {
    super::policy::certified_key(bytes).ok_or_else(invalid)
}

pub(super) fn public(path: &Path) -> io::Result<String> {
    let bytes = read(path)?;
    encoded_public(&certified(&bytes)?)
}

pub(super) fn encoded_public(key: &CertifiedKey) -> io::Result<String> {
    super::policy::printed_public_key(key).ok_or_else(invalid)
}

pub(super) fn generate(path: &Path, replace: bool) -> io::Result<String> {
    generate_with_lock(path, replace, None)
}

pub(super) fn generate_with_lock(
    path: &Path,
    replace: bool,
    locked: Option<&File>,
) -> io::Result<String> {
    let (dir, name) = parent(path, locked.is_some())?;
    let here = fs::fstat(&dir)?;
    let held = locked.map(fs::fstat).transpose()?;
    if held.is_none_or(|s| (s.st_dev, s.st_ino) != (here.st_dev, here.st_ino)) {
        dir.lock()?;
    }
    let incumbent = match fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if replace => {
            check_file(&stat)?;
            Some(stat)
        }
        Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists)),
        Err(rustix::io::Errno::NOENT) => None,
        Err(error) => return Err(error.into()),
    };
    let mut document = Zeroizing::new([0; 48]);
    document[..16].copy_from_slice(ED25519_PKCS8);
    ring::rand::SystemRandom::new()
        .fill(&mut document[16..])
        .map_err(|_| invalid())?;
    let public = encoded_public(&certified(document.as_ref())?)?;
    let staged = format!(".edge-key-{}", uuid::Uuid::new_v4().simple());
    let file = File::from(fs::openat(
        &dir,
        staged.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let publish = || -> io::Result<()> {
        fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
        (&file).write_all(document.as_ref())?;
        file.sync_all()?;
        let retained = fs::fstat(&dir)?;
        let current = fs::fstat(parent(path, false)?.0)?;
        if (retained.st_dev, retained.st_ino) != (current.st_dev, current.st_ino) {
            return Err(unsafe_file());
        }
        if let Some(incumbent) = incumbent {
            let current = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            check_file(&current)?;
            if (incumbent.st_dev, incumbent.st_ino) != (current.st_dev, current.st_ino) {
                return Err(unsafe_file());
            }
            fs::renameat(&dir, staged.as_str(), &dir, name)?;
        } else {
            fs::renameat_with(
                &dir,
                staged.as_str(),
                &dir,
                name,
                fs::RenameFlags::NOREPLACE,
            )?;
        }
        Ok(())
    };
    if let Err(error) = publish() {
        let _ = fs::unlinkat(&dir, staged.as_str(), AtFlags::empty());
        return Err(error);
    }
    dir.sync_all()?;
    Ok(public)
}
