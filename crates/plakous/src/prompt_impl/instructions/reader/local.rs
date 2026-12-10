//! The reader of this process's own filesystem.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{Mode, OFlags};

use super::super::INSTRUCTION_FILE_NAME;
use super::{
    DirectoryAnswer, DirectoryRefusal, InstructionChainEntry, InstructionSourceReader,
    SourceEntryKind, SourceFile, SourceReadError, SourceResolution,
};

/// The reader of this process's own filesystem.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LocalInstructionSourceReader;

impl InstructionSourceReader for LocalInstructionSourceReader {
    fn canonicalize(&self, path: &Path) -> Result<SourceResolution, SourceReadError> {
        Ok(match std::fs::canonicalize(path) {
            Ok(path) => SourceResolution::Resolved(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => SourceResolution::NotFound,
            Err(_) => SourceResolution::Unresolvable,
        })
    }

    fn anchored_directory(&self, directory: &Path) -> Result<DirectoryAnswer, SourceReadError> {
        Ok(match open_absolute_directory(directory) {
            Err(refusal) => DirectoryAnswer::Refused(refusal),
            Ok(opened) => match opened.metadata() {
                Err(_) => DirectoryAnswer::Refused(DirectoryRefusal::Unreadable),
                Ok(metadata) if metadata.is_dir() => DirectoryAnswer::Directory,
                Ok(_) => DirectoryAnswer::NotDirectory,
            },
        })
    }

    fn read_instruction_chain(
        &self,
        directory: &Path,
        components: &[OsString],
        limit: usize,
    ) -> Result<Vec<InstructionChainEntry>, SourceReadError> {
        let mut entries = Vec::with_capacity(components.len() + 1);
        let mut opened = match open_absolute_directory(directory) {
            Ok(opened) => opened,
            Err(refusal) => {
                entries.push(InstructionChainEntry::Unopened(refusal));
                return Ok(entries);
            }
        };
        let mut physical_directory = directory.to_path_buf();
        for index in 0..=components.len() {
            entries.push(InstructionChainEntry::File(read_instruction_file(
                &opened, limit,
            )));
            if let Some(component) = components.get(index) {
                match open_child_directory(&opened, component, &physical_directory) {
                    Ok(child) => opened = child,
                    Err(refusal) => {
                        entries.push(InstructionChainEntry::Unopened(refusal));
                        return Ok(entries);
                    }
                }
                physical_directory.push(component);
            }
        }
        Ok(entries)
    }

    fn is_directory(&self, path: &Path) -> Result<bool, SourceReadError> {
        Ok(path.is_dir())
    }

    fn entry_kind(&self, path: &Path) -> Result<Option<SourceEntryKind>, SourceReadError> {
        let Ok(metadata) = path.symlink_metadata() else {
            return Ok(None);
        };
        Ok(Some(if metadata.is_symlink() {
            SourceEntryKind::Link
        } else if metadata.is_dir() {
            SourceEntryKind::Directory
        } else {
            SourceEntryKind::Other
        }))
    }

    fn directory_entries(
        &self,
        directory: &Path,
    ) -> Result<Option<Vec<OsString>>, SourceReadError> {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return Ok(None);
        };
        Ok(entries
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()
            .ok())
    }

    fn read_file(
        &self,
        path: &Path,
        max_len: u64,
        limit: usize,
    ) -> Result<SourceFile, SourceReadError> {
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SourceFile::Missing);
            }
            Err(_) => return Ok(SourceFile::Unreadable),
            Ok(metadata) if metadata.is_symlink() => return Ok(SourceFile::Unsafe),
            Ok(metadata) if !metadata.is_file() => return Ok(SourceFile::NotRegular),
            Ok(_) => {}
        }
        let Ok(descriptor) = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return Ok(SourceFile::Unsafe);
        };
        Ok(read_opened_file(
            File::from(descriptor),
            Some(max_len),
            limit,
        ))
    }
}

/// Reads the instruction file of an opened directory: no link, no blocking
/// open, at most `limit + 1` bytes.
fn read_instruction_file(directory: &File, limit: usize) -> SourceFile {
    let descriptor = match rustix::fs::openat(
        directory,
        INSTRUCTION_FILE_NAME,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(error) if error == rustix::io::Errno::NOENT => return SourceFile::Missing,
        Err(_) => return SourceFile::Unsafe,
    };
    read_opened_file(File::from(descriptor), None, limit)
}

fn read_opened_file(file: File, max_len: Option<u64>, limit: usize) -> SourceFile {
    let Ok(metadata) = file.metadata() else {
        return SourceFile::Unreadable;
    };
    if !metadata.is_file() {
        return SourceFile::NotRegular;
    }
    if max_len.is_some_and(|max_len| metadata.len() > max_len) {
        return SourceFile::TooLarge;
    }
    let mut bytes = Vec::new();
    let take = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    if file.take(take).read_to_end(&mut bytes).is_err() {
        return SourceFile::Unreadable;
    }
    SourceFile::Bytes(bytes)
}

fn open_absolute_directory(path: &Path) -> Result<File, DirectoryRefusal> {
    if !path.is_absolute() {
        return Err(DirectoryRefusal::Unsafe { path: path.into() });
    }
    let mut directory = File::open("/").map_err(|_| DirectoryRefusal::Unreadable)?;
    let mut traversed = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(value) => {
                directory = open_child_directory(&directory, value, &traversed)?;
                traversed.push(value);
            }
            _ => return Err(DirectoryRefusal::Unsafe { path: path.into() }),
        }
    }
    Ok(directory)
}

fn open_child_directory(
    parent: &File,
    name: &OsStr,
    parent_path: &Path,
) -> Result<File, DirectoryRefusal> {
    rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|_| DirectoryRefusal::Unsafe {
        path: parent_path.join(name),
    })
}
