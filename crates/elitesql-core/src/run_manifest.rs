//! Atomic manifest for the disposable primary-index LSM runs.
//!
//! Canonical visibility still comes from `manifest` + segments + WAL. This
//! file only says which immutable paged runs together cover one exact segment
//! generation. A missing, stale, or damaged run manifest is rebuilt from the
//! canonical segments.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use ulid::Ulid;

use crate::error::{Error, Result};
use crate::manifest::{fsync_dir, PublishOutcome};

pub(crate) const PRIMARY_RUN_MANIFEST: &str = "primary.runs";
const MAGIC: &[u8; 8] = b"ESQLRUN1";
const DERIVED_MAGIC: &[u8; 8] = b"ESQLDRN1";
const FORMAT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrimaryRunMeta {
    pub file: String,
    pub level: u8,
    pub bytes: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PrimaryRunManifest {
    format: u32,
    pub generation: u64,
    pub runs: Vec<PrimaryRunMeta>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DerivedRunKind {
    Secondary,
    Text,
    /// Immutable HNSW graphs; `generation` is the newest commit the run set
    /// covers completely, and the set stays usable as a prefix of any later
    /// committed state.
    Vector,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DerivedRunMeta {
    pub file: String,
    pub level: u8,
    pub bytes: u64,
    pub generation: u64,
}

/// Run set for one disposable equality or full-text index. `aux` is reserved
/// for kind-specific exact aggregate state (BM25 uses document count and total
/// token length); equality indexes leave it at zero.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DerivedRunManifest {
    format: u32,
    pub kind: DerivedRunKind,
    pub table: String,
    pub column: String,
    pub generation: u64,
    pub runs: Vec<DerivedRunMeta>,
    pub aux: [u64; 2],
}

pub(crate) struct PreparedDerivedRunManifest {
    tmp: std::path::PathBuf,
    target: std::path::PathBuf,
    parent: std::path::PathBuf,
}

pub(crate) struct PreparedPrimaryRunManifest {
    tmp: std::path::PathBuf,
    target: std::path::PathBuf,
    parent: std::path::PathBuf,
}

impl Drop for PreparedPrimaryRunManifest {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

impl Drop for PreparedDerivedRunManifest {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

impl PrimaryRunManifest {
    pub(crate) fn new(generation: u64, runs: Vec<PrimaryRunMeta>) -> Self {
        Self {
            format: FORMAT,
            generation,
            runs,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let body = serde_json::to_vec(self).expect("run manifest always serializes");
        let mut bytes = Vec::with_capacity(16 + body.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 16 || &bytes[..8] != MAGIC {
            return Err(Error::Corrupt("primary run manifest: bad magic".into()));
        }
        let stored_crc = u32::from_le_bytes(bytes[8..12].try_into().expect("four bytes"));
        let body_len = u32::from_le_bytes(bytes[12..16].try_into().expect("four bytes")) as usize;
        let body = bytes
            .get(16..16usize.saturating_add(body_len))
            .filter(|_| bytes.len() == 16 + body_len)
            .ok_or_else(|| Error::Corrupt("primary run manifest: truncated body".into()))?;
        if crc32fast::hash(body) != stored_crc {
            return Err(Error::Corrupt("primary run manifest: crc mismatch".into()));
        }
        let manifest: Self = serde_json::from_slice(body)
            .map_err(|error| Error::Corrupt(format!("primary run manifest: {error}")))?;
        if manifest.format != FORMAT {
            return Err(Error::Corrupt(format!(
                "primary run manifest: unsupported format {}",
                manifest.format
            )));
        }
        if manifest.runs.iter().any(|run| {
            run.file.is_empty()
                || run.file.contains('/')
                || run.file.contains('\\')
                || run.file == "."
                || run.file == ".."
        }) {
            return Err(Error::Corrupt(
                "primary run manifest: invalid run filename".into(),
            ));
        }
        Ok(manifest)
    }

    pub(crate) fn load(indexes_dir: &Path, expected_generation: u64) -> Result<Self> {
        let manifest = read_manifest(&indexes_dir.join(PRIMARY_RUN_MANIFEST))?;
        if manifest.generation == expected_generation {
            Ok(manifest)
        } else {
            Err(Error::Corrupt(
                "primary run manifest: stale generation".into(),
            ))
        }
    }

    pub(crate) fn publish(&self, indexes_dir: &Path) -> Result<()> {
        self.prepare(indexes_dir)?.publish()
    }

    /// Write and sync a complete primary run-set replacement without exposing
    /// it. The disposable manifest can be prepared while commits continue.
    pub(crate) fn prepare(&self, indexes_dir: &Path) -> Result<PreparedPrimaryRunManifest> {
        fs::create_dir_all(indexes_dir)?;
        let current = indexes_dir.join(PRIMARY_RUN_MANIFEST);
        let tmp = indexes_dir.join(format!(
            "{PRIMARY_RUN_MANIFEST}.{}.primary-pending.tmp",
            Ulid::new()
        ));
        let mut file = File::create(&tmp)?;
        file.write_all(&self.encode())?;
        file.sync_all()?;
        Ok(PreparedPrimaryRunManifest {
            tmp,
            target: current,
            parent: indexes_dir.to_owned(),
        })
    }

    /// Files the on-disk manifest lists. `None` when a manifest exists but
    /// cannot be read (I/O error or damage): callers sweeping orphans must
    /// then do nothing rather than treat every run as unreferenced.
    pub(crate) fn referenced_files(indexes_dir: &Path) -> Option<Vec<String>> {
        match fs::read(indexes_dir.join(PRIMARY_RUN_MANIFEST)) {
            Ok(bytes) => Self::decode(&bytes)
                .ok()
                .map(|manifest| manifest.runs.into_iter().map(|run| run.file).collect()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
            Err(_) => None,
        }
    }
}

impl PreparedPrimaryRunManifest {
    pub(crate) fn publish(mut self) -> Result<()> {
        // This manifest is disposable: one atomic replacement is sufficient.
        // A damaged file is rebuilt from canonical segments, so keeping a
        // second full run set would double disk residency after promotions.
        fs::rename(&self.tmp, &self.target)?;
        self.tmp.clear();
        fsync_dir(&self.parent)
    }
}

impl DerivedRunManifest {
    pub(crate) fn new(
        kind: DerivedRunKind,
        table: &str,
        column: &str,
        generation: u64,
        runs: Vec<DerivedRunMeta>,
        aux: [u64; 2],
    ) -> Self {
        Self {
            format: FORMAT,
            kind,
            table: table.to_owned(),
            column: column.to_owned(),
            generation,
            runs,
            aux,
        }
    }

    fn encode(&self) -> Vec<u8> {
        encode_envelope(DERIVED_MAGIC, self)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let manifest: Self = decode_envelope(DERIVED_MAGIC, bytes, "derived run manifest")?;
        if manifest.format != FORMAT {
            return Err(Error::Corrupt(format!(
                "derived run manifest: unsupported format {}",
                manifest.format
            )));
        }
        if manifest.table.is_empty()
            || manifest.column.is_empty()
            || manifest.runs.iter().any(|run| !valid_filename(&run.file))
        {
            return Err(Error::Corrupt(
                "derived run manifest: invalid identity or filename".into(),
            ));
        }
        Ok(manifest)
    }

    #[cfg(test)]
    pub(crate) fn load(
        path: &Path,
        kind: DerivedRunKind,
        table: &str,
        column: &str,
        expected_generation: u64,
    ) -> Result<Self> {
        let manifest = Self::decode(&fs::read(path)?)?;
        if manifest.kind != kind
            || manifest.table != table
            || manifest.column != column
            || manifest.generation != expected_generation
        {
            return Err(Error::Corrupt(
                "derived run manifest: stale or mismatched identity".into(),
            ));
        }
        Ok(manifest)
    }

    /// Like [`Self::load`], but accepts any generation up to
    /// `committed_version`. Vector run sets remain valid as a prefix: every
    /// change committed after the manifest generation is replayed from the
    /// canonical data on open, so a manifest that predates the last commits
    /// (a crash before the clean-close publication) still avoids a rebuild.
    pub(crate) fn load_at_most(
        path: &Path,
        kind: DerivedRunKind,
        table: &str,
        column: &str,
        committed_version: u64,
    ) -> Result<Self> {
        let manifest = Self::decode(&fs::read(path)?)?;
        if manifest.kind != kind
            || manifest.table != table
            || manifest.column != column
            || manifest.generation > committed_version
        {
            return Err(Error::Corrupt(
                "derived run manifest: stale or mismatched identity".into(),
            ));
        }
        Ok(manifest)
    }

    pub(crate) fn publish(&self, path: &Path) -> Result<()> {
        match self.prepare(path)?.publish()? {
            PublishOutcome::Complete => Ok(()),
            PublishOutcome::SyncFailed(error) => Err(error.into()),
        }
    }

    /// Write and sync a complete replacement without making it visible.
    /// The caller may perform this phase without holding the commit mutex.
    pub(crate) fn prepare(&self, path: &Path) -> Result<PreparedDerivedRunManifest> {
        let parent = path
            .parent()
            .ok_or_else(|| Error::InvalidArgument("run manifest has no parent".into()))?;
        fs::create_dir_all(parent)?;
        let target = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::InvalidArgument("run manifest has no utf8 filename".into()))?;
        let tmp = parent.join(format!("{target}.{}.derived-pending.tmp", Ulid::new()));
        let mut file = File::create(&tmp)?;
        file.write_all(&self.encode())?;
        file.sync_all()?;
        Ok(PreparedDerivedRunManifest {
            tmp,
            target: path.to_owned(),
            parent: parent.to_owned(),
        })
    }

    /// Files the on-disk manifest lists for this index. A missing manifest
    /// references nothing; an unreadable one yields `None` so orphan sweeps
    /// skip the index instead of deleting its live runs.
    pub(crate) fn referenced_files(
        path: &Path,
        kind: DerivedRunKind,
        table: &str,
        column: &str,
    ) -> Option<Vec<String>> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
            Err(_) => return None,
        };
        Some(
            Self::decode(&bytes)
                .ok()
                .filter(|manifest| {
                    manifest.kind == kind && manifest.table == table && manifest.column == column
                })
                .into_iter()
                .flat_map(|manifest| manifest.runs)
                .map(|run| run.file)
                .collect(),
        )
    }
}

impl PreparedDerivedRunManifest {
    /// Atomically expose an already-synced replacement. A directory-sync
    /// failure is distinguished because the rename has logically published
    /// the disposable manifest even though crash persistence is uncertain.
    pub(crate) fn publish(mut self) -> Result<PublishOutcome> {
        fs::rename(&self.tmp, &self.target)?;
        self.tmp.clear();
        Ok(match fsync_dir(&self.parent) {
            Ok(()) => PublishOutcome::Complete,
            Err(Error::Io(error)) => PublishOutcome::SyncFailed(error),
            Err(error) => PublishOutcome::SyncFailed(std::io::Error::other(error.to_string())),
        })
    }
}

fn valid_filename(file: &str) -> bool {
    !file.is_empty() && !file.contains('/') && !file.contains('\\') && file != "." && file != ".."
}

fn encode_envelope(magic: &[u8; 8], value: &impl Serialize) -> Vec<u8> {
    let body = serde_json::to_vec(value).expect("run manifest always serializes");
    let mut bytes = Vec::with_capacity(16 + body.len());
    bytes.extend_from_slice(magic);
    bytes.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
    bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&body);
    bytes
}

fn decode_envelope<T: for<'de> Deserialize<'de>>(
    magic: &[u8; 8],
    bytes: &[u8],
    label: &str,
) -> Result<T> {
    if bytes.len() < 16 || &bytes[..8] != magic {
        return Err(Error::Corrupt(format!("{label}: bad magic")));
    }
    let stored_crc = u32::from_le_bytes(bytes[8..12].try_into().expect("four bytes"));
    let body_len = u32::from_le_bytes(bytes[12..16].try_into().expect("four bytes")) as usize;
    let body = bytes
        .get(16..16usize.saturating_add(body_len))
        .filter(|_| bytes.len() == 16 + body_len)
        .ok_or_else(|| Error::Corrupt(format!("{label}: truncated body")))?;
    if crc32fast::hash(body) != stored_crc {
        return Err(Error::Corrupt(format!("{label}: crc mismatch")));
    }
    serde_json::from_slice(body).map_err(|error| Error::Corrupt(format!("{label}: {error}")))
}

fn read_manifest(path: &Path) -> Result<PrimaryRunManifest> {
    PrimaryRunManifest::decode(&fs::read(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_atomic_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let first = PrimaryRunManifest::new(
            7,
            vec![PrimaryRunMeta {
                file: "primary.pidx".into(),
                level: 7,
                bytes: 42,
                generation: 7,
            }],
        );
        first.publish(dir.path()).unwrap();
        let second = PrimaryRunManifest::new(8, Vec::new());
        second.publish(dir.path()).unwrap();
        assert!(PrimaryRunManifest::load(dir.path(), 7).is_err());
        assert!(PrimaryRunManifest::load(dir.path(), 8).is_ok());
        assert!(PrimaryRunManifest::load(dir.path(), 9).is_err());
    }

    #[test]
    fn rejects_traversal_filenames() {
        let manifest = PrimaryRunManifest::new(
            1,
            vec![PrimaryRunMeta {
                file: "../segment".into(),
                level: 0,
                bytes: 1,
                generation: 1,
            }],
        );
        assert!(PrimaryRunManifest::decode(&manifest.encode()).is_err());
    }

    #[test]
    fn derived_manifest_checks_identity_generation_and_crc() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc.sidx.runs");
        let manifest = DerivedRunManifest::new(
            DerivedRunKind::Secondary,
            "items",
            "group",
            9,
            vec![DerivedRunMeta {
                file: "abc-L0-run.sidx.run".into(),
                level: 0,
                bytes: 12,
                generation: 9,
            }],
            [0, 0],
        );
        manifest.publish(&path).unwrap();
        assert!(
            DerivedRunManifest::load(&path, DerivedRunKind::Secondary, "items", "group", 9).is_ok()
        );
        assert!(
            DerivedRunManifest::load(&path, DerivedRunKind::Text, "items", "group", 9).is_err()
        );
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert!(
            DerivedRunManifest::load(&path, DerivedRunKind::Secondary, "items", "group", 9)
                .is_err()
        );
    }
}
