//! The owner floor a runner keeps across restarts: the newest owner it
//! accepted for each host's line, and the host instance that holds it (spec
//! 01 §8.4). A restarted runner refuses an owner older than its floor, so a
//! host that lost a line to a newer head cannot act on it through a runner
//! restart, and accepts the floor owner itself only from its holder, so a
//! sibling process of the host cannot take the line by presenting it.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::protocol::LineOwner;
use serde::{Deserialize, Serialize};

/// One line's floor: the newest owner accepted for it and the host instance
/// whose transfer it accepted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Floor {
    /// The accepted owner.
    pub owner: LineOwner,
    /// The host instance holding the line.
    pub holder: String,
}

/// Owner floors in one JSON file, replaced atomically on every change.
pub struct FileOwnerFloors {
    directory: File,
    path: PathBuf,
    floors: Mutex<BTreeMap<String, BTreeMap<String, Floor>>>,
}

impl FileOwnerFloors {
    /// The floors recorded at `path`; a missing file records none.
    ///
    /// # Errors
    ///
    /// The file exists but cannot be read or decoded, including a file of
    /// an earlier format: the error names the file and the remedy. There is
    /// no fallback, since dropping floors silently would drop the fence they
    /// keep.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        Self::open_at(crate::home::private_directory(parent, parent)?, path)
    }

    pub(crate) fn open_at(directory: File, path: PathBuf) -> io::Result<Self> {
        let floors = Self::read(&directory, &path, true)?;
        Ok(Self {
            directory,
            path,
            floors: Mutex::new(floors),
        })
    }

    fn read(
        directory: &File,
        path: &Path,
        missing_ok: bool,
    ) -> io::Result<BTreeMap<String, BTreeMap<String, Floor>>> {
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        match crate::home::read_at(directory, Path::new(name)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the runner's owner floors cannot be read ({error}); keep {} intact \
                         and finish or stop its jobs with the build that wrote it before \
                         repairing the record without discarding owner fences",
                        path.display()
                    ),
                )
            }),
            Err(error) if missing_ok && error.kind() == io::ErrorKind::NotFound => {
                Ok(BTreeMap::new())
            }
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    /// The file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn reload(&self) -> io::Result<()> {
        let mut floors = self.floors.lock().unwrap_or_else(PoisonError::into_inner);
        *floors = Self::read(&self.directory, &self.path, floors.is_empty())?;
        Ok(())
    }

    pub(crate) fn load(&self) -> Vec<(String, Floor)> {
        let floors = self.floors.lock().unwrap_or_else(PoisonError::into_inner);
        floors
            .iter()
            .flat_map(|(host, lines)| {
                lines
                    .values()
                    .map(move |floor| (host.clone(), floor.clone()))
            })
            .collect()
    }

    pub(crate) fn record(&self, host: &str, floor: &Floor) -> io::Result<()> {
        let mut floors = self.floors.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = floors.clone();
        next.entry(host.to_owned())
            .or_default()
            .insert(floor.owner.line.clone(), floor.clone());
        crate::home::write_private(
            &self.directory,
            Path::new(self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?),
            &serde_json::to_vec(&next).map_err(io::Error::other)?,
        )?;
        *floors = next;
        Ok(())
    }
}
