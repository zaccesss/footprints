//! content-addressed blob store.
//!
//! each blob is named by the BLAKE3 hash of its uncompressed bytes and stored zstd compressed
//! under `blobs/<first two hex chars>/<rest>`. Identical content is stored once.

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// zstd level 3 is the library default and keeps hook latency low; higher levels cost more
/// time than they save on typical source files.
const ZSTD_LEVEL: i32 = 3;

/// the floor of the blob size cap. Every blob footprints writes itself is a file under the
/// file size limit or a manifest, so this is far above anything honest.
const MIN_BLOB_CAP: u64 = 32 * 1024 * 1024;

/// overrides the largest uncompressed blob footprints will read.
pub const MAX_BLOB_BYTES_VAR: &str = "FOOTPRINTS_MAX_BLOB_BYTES";

pub struct BlobStore {
    root: PathBuf,
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// true for exactly 64 lowercase hex characters, the only spelling of a BLAKE3 hash that
/// footprints writes. Anything else is refused before it becomes a path.
pub fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// the largest uncompressed blob that is read: `FOOTPRINTS_MAX_BLOB_BYTES` when set, otherwise 8
/// times the larger of the file size limit and 32 MiB (256 MiB by default). A manifest for a large tree
/// can be bigger than any one file, hence the headroom. Zero or a value that is not a whole
/// number falls back to the default.
pub fn max_blob_bytes() -> u64 {
    let set = std::env::var(MAX_BLOB_BYTES_VAR)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0);
    set.unwrap_or_else(|| {
        crate::snapshot::max_file_bytes()
            .max(MIN_BLOB_CAP)
            .saturating_mul(8)
    })
}

/// the error for a blob too large to read under the size cap. It says nothing about damage:
/// the same blob reads once `FOOTPRINTS_MAX_BLOB_BYTES` is raised.
#[derive(Debug)]
pub struct OverCap {
    cap: u64,
    /// the compressed file alone is too large, so none of it was decoded
    compressed: bool,
}

impl std::fmt::Display for OverCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.compressed {
            write!(
                f,
                "it is larger than a blob under the {}-byte limit could be",
                self.cap
            )
        } else {
            write!(
                f,
                "it expands past the {}-byte limit ({MAX_BLOB_BYTES_VAR})",
                self.cap
            )
        }
    }
}

impl std::error::Error for OverCap {}

/// the size cap at work in `e`, if that is why a blob could not be read.
pub fn over_cap(e: &anyhow::Error) -> Option<&OverCap> {
    e.chain().find_map(|c| c.downcast_ref::<OverCap>())
}

/// the most bytes zstd can need for `cap` bytes of input, so a larger compressed file cannot
/// hold a blob under the cap.
fn compressed_cap(cap: u64) -> u64 {
    let cap = usize::try_from(cap).unwrap_or(usize::MAX / 2);
    (zstd::zstd_safe::compress_bound(cap) as u64).saturating_add(4096)
}

/// decompresses `compressed` while feeding every byte to `sink`, refusing once the output
/// passes `cap`. A small file that expands without end is stopped at the cap, never held
/// in memory.
fn decode_capped(compressed: impl Read, cap: u64, mut sink: impl FnMut(&[u8])) -> Result<()> {
    let mut dec = zstd::stream::read::Decoder::new(compressed)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = dec.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        total += n as u64;
        if total > cap {
            return Err(OverCap {
                cap,
                compressed: false,
            }
            .into());
        }
        sink(&buf[..n]);
    }
}

/// the hash of what `compressed` expands to, with the size cap applied.
fn hash_compressed(compressed: impl Read, cap: u64) -> Result<String> {
    let mut h = blake3::Hasher::new();
    decode_capped(compressed, cap, |b| {
        h.update(b);
    })?;
    Ok(h.finalize().to_hex().to_string())
}

/// opens a stored or archived blob without following a link and checks it is a regular file
/// no larger than a capped blob could compress to.
fn open_blob_file(path: &Path, cap: u64) -> Result<fs::File> {
    let md = fs::symlink_metadata(path)?;
    if !md.is_file() {
        bail!("it is not a regular file");
    }
    let mut o = fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK keeps a pipe swapped in after the check above from blocking the open; it
        // changes nothing for a regular file
        o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = o.open(path)?;
    // checked again on the open file, since the name could have been swapped meanwhile
    let md = f.metadata()?;
    if !md.is_file() {
        bail!("it is not a regular file");
    }
    if md.len() > compressed_cap(cap) {
        return Err(OverCap {
            cap,
            compressed: true,
        }
        .into());
    }
    Ok(f)
}

/// reads an already compressed blob from outside the store, such as one in a pruned archive.
/// The file is read once without following a link and within the size cap. Returns its
/// compressed bytes when what they expand to matches `hash`.
fn read_compressed(from: &Path, hash: &str) -> Result<Vec<u8>> {
    let cap = max_blob_bytes();
    let f = open_blob_file(from, cap)?;
    let mut compressed = Vec::new();
    f.take(compressed_cap(cap).saturating_add(1))
        .read_to_end(&mut compressed)?;
    if compressed.len() as u64 > compressed_cap(cap) {
        return Err(OverCap {
            cap,
            compressed: true,
        }
        .into());
    }
    if hash_compressed(&compressed[..], cap)? != hash {
        bail!("its contents do not match its name");
    }
    Ok(compressed)
}

/// checks a blob file outside the store, such as one in a pruned archive: a regular file that
/// is not a link, within the size cap, whose contents match `hash`. Reads it once as a stream.
pub fn verify_file(path: &Path, hash: &str) -> Result<()> {
    if !is_hash(hash) {
        bail!("invalid blob hash");
    }
    let cap = max_blob_bytes();
    let f = open_blob_file(path, cap)?;
    if hash_compressed(std::io::BufReader::new(f), cap)? != hash {
        bail!("its contents do not match its name");
    }
    Ok(())
}

/// reads a blob file outside the store, such as a manifest in a pruned archive, with the
/// same checks as [`verify_file`]. Returns what it expands to.
pub fn read_file(path: &Path, hash: &str) -> Result<Vec<u8>> {
    if !is_hash(hash) {
        bail!("invalid blob hash");
    }
    let cap = max_blob_bytes();
    let f = open_blob_file(path, cap)?;
    let mut bytes = Vec::new();
    decode_capped(std::io::BufReader::new(f), cap, |b| {
        bytes.extend_from_slice(b)
    })?;
    if hash_bytes(&bytes) != hash {
        bail!("its contents do not match its name");
    }
    Ok(bytes)
}

impl BlobStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        crate::store::private_dir(&root)
            .with_context(|| format!("creating blob directory {}", root.display()))?;
        Ok(Self { root })
    }

    pub(crate) fn path_for(&self, hash: &str) -> Result<PathBuf> {
        if !is_hash(hash) {
            bail!("invalid blob hash {:?}", crate::output::sanitise(hash));
        }
        Ok(self.root.join(&hash[..2]).join(&hash[2..]))
    }

    pub fn contains(&self, hash: &str) -> bool {
        self.path_for(hash).map(|p| p.exists()).unwrap_or(false)
    }

    /// the compressed size on disk. None when the blob is not stored.
    pub fn stored_size(&self, hash: &str) -> Option<u64> {
        let p = self.path_for(hash).ok()?;
        std::fs::metadata(p).ok().map(|m| m.len())
    }

    /// storing the same bytes twice writes nothing new, which is what keeps repeated
    /// snapshots of an unchanged tree cheap.
    pub fn put(&self, bytes: &[u8]) -> Result<String> {
        let hash = hash_bytes(bytes);
        let path = self.path_for(&hash)?;
        if path.exists() {
            return Ok(hash);
        }
        let dir = path.parent().expect("blob path has a parent");
        if !dir.exists() {
            crate::store::private_dir(dir)?;
        }
        let compressed = zstd::encode_all(bytes, ZSTD_LEVEL)?;
        self.write_compressed(&hash, dir, &compressed, false)?;
        Ok(hash)
    }

    /// copies an already compressed blob into the store, such as one from a pruned archive.
    /// The file is read once without following a link and within the size cap. It is stored
    /// only when what it expands to matches `hash`. Returns true when the blob was written,
    /// false when the store already held it.
    pub fn put_compressed(&self, hash: &str, from: &Path) -> Result<bool> {
        let path = self.path_for(hash)?;
        if path.exists() {
            return Ok(false);
        }
        let compressed = read_compressed(from, hash)?;
        let dir = path.parent().expect("blob path has a parent");
        if !dir.exists() {
            crate::store::private_dir(dir)?;
        }
        self.write_compressed(hash, dir, &compressed, false)?;
        Ok(true)
    }

    /// puts a checked copy from outside the store, such as one in a pruned archive, in place
    /// of a stored blob that can no longer be read. The copy is checked as
    /// [`BlobStore::put_compressed`] checks one, written beside the old file and renamed over
    /// it, so a reader sees one whole file or the other.
    pub fn replace_compressed(&self, hash: &str, from: &Path) -> Result<()> {
        let path = self.path_for(hash)?;
        // the copy is named, so a fault in it is told apart from one writing the stored file
        let compressed =
            read_compressed(from, hash).with_context(|| format!("reading {}", from.display()))?;
        let dir = path.parent().expect("blob path has a parent");
        if !dir.exists() {
            crate::store::private_dir(dir)?;
        }
        self.write_compressed(hash, dir, &compressed, true)
    }

    fn write_compressed(
        &self,
        hash: &str,
        dir: &Path,
        compressed: &[u8],
        replace: bool,
    ) -> Result<()> {
        let path = dir.join(&hash[2..]);
        // write to a unique temporary name then rename, so two hooks racing on the same
        // content never leave a half-written blob behind
        let tmp = dir.join(format!(
            ".tmp-{}-{}-{}",
            std::process::id(),
            &hash[2..10],
            nanos_now()
        ));
        {
            let mut f = private_file(&tmp)?;
            f.write_all(compressed)?;
            f.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            // Windows refuses to replace a blob another process is reading. A new blob's bytes
            // are then already there, so that race is harmless. A replacement has not happened
            if replace || !path.exists() {
                return Err(e.into());
            }
        }
        Ok(())
    }

    pub fn put_file(&self, path: &Path) -> Result<String> {
        let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        self.put(&bytes)
    }

    pub fn get(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.path_for(hash)?;
        if fs::symlink_metadata(&path).is_err() {
            bail!("blob {hash} is missing from the store");
        }
        let cap = max_blob_bytes();
        let f = open_blob_file(&path, cap).with_context(|| format!("reading blob {hash}"))?;
        let mut bytes = Vec::new();
        decode_capped(std::io::BufReader::new(f), cap, |b| {
            bytes.extend_from_slice(b)
        })
        .with_context(|| format!("reading blob {hash}"))?;
        if hash_bytes(&bytes) != hash {
            bail!("blob {hash} is corrupt: its contents no longer match its hash");
        }
        Ok(bytes)
    }

    /// used by tests to prove deduplication.
    pub fn count(&self) -> Result<usize> {
        let mut n = 0;
        for shard in fs::read_dir(&self.root)? {
            let shard = shard?;
            if shard.file_type()?.is_dir() {
                for entry in fs::read_dir(shard.path())? {
                    let name = entry?.file_name();
                    if !name.to_string_lossy().starts_with(".tmp-") {
                        n += 1;
                    }
                }
            }
        }
        Ok(n)
    }
}

/// blobs are copies of files that may be secret, so they are readable by the owner only
/// whatever the umask.
fn private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

fn nanos_now() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        let a = store.put(b"hello world\n").unwrap();
        let b = store.put(b"hello world\n").unwrap();
        let c = store.put(b"something else\n").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(store.count().unwrap(), 2);
        assert_eq!(store.get(&a).unwrap(), b"hello world\n");
        assert_eq!(store.get(&c).unwrap(), b"something else\n");
    }

    #[test]
    fn blobs_are_compressed() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        let big = vec![b'a'; 100_000];
        let h = store.put(&big).unwrap();
        let on_disk = fs::metadata(store.path_for(&h).unwrap()).unwrap().len();
        assert!(on_disk < 1_000, "expected compression, got {on_disk} bytes");
        assert_eq!(store.get(&h).unwrap(), big);
    }

    #[test]
    fn corrupt_blob_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        let h = store.put(b"original").unwrap();
        let p = store.path_for(&h).unwrap();
        fs::write(&p, zstd::encode_all(&b"tampered"[..], 3).unwrap()).unwrap();
        assert!(store.get(&h).is_err());
    }

    #[test]
    fn rejects_bad_hash() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        assert!(store.get("../../etc/passwd").is_err());
    }

    #[test]
    fn path_for_takes_only_a_full_lowercase_hash() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        let h = hash_bytes(b"x");
        assert!(store.path_for(&h).is_ok());
        assert!(store.path_for(&h[..63]).is_err(), "one short");
        assert!(store.path_for("abc").is_err(), "short");
        assert!(store.path_for(&format!("{h}0")).is_err(), "one long");
        assert!(store.path_for(&h.to_uppercase()).is_err(), "uppercase");
        assert!(is_hash(&h));
        assert!(!is_hash(&h.to_uppercase()));
    }

    #[test]
    fn put_compressed_reports_only_what_it_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        let file = |bytes: &[u8]| {
            let p = dir.path().join(hash_bytes(bytes));
            fs::write(&p, zstd::encode_all(bytes, 3).unwrap()).unwrap();
            p
        };
        let held = store.put(b"already here").unwrap();
        assert!(
            !store.put_compressed(&held, &file(b"already here")).unwrap(),
            "a blob the store already held is not reported as written"
        );
        let new = hash_bytes(b"new");
        assert!(store.put_compressed(&new, &file(b"new")).unwrap());
        assert!(!store.put_compressed(&new, &file(b"new")).unwrap());
        assert_eq!(store.get(&new).unwrap(), b"new");
    }

    #[test]
    fn decoding_stops_at_the_cap() {
        let big = vec![0u8; 1_000_000];
        let compressed = zstd::encode_all(&big[..], 3).unwrap();
        assert!(compressed.len() < 1_000, "a bomb is small on disk");
        let mut seen = 0usize;
        let r = decode_capped(&compressed[..], 100_000, |b| seen += b.len());
        assert!(r.is_err(), "a blob past the cap is refused");
        assert!(seen <= 100_000, "nothing past the cap reaches the sink");
        assert_eq!(
            hash_compressed(&compressed[..], 1_000_000).unwrap(),
            hash_bytes(&big)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_blob_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        let h = store.put(b"real").unwrap();
        let p = store.path_for(&h).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        fs::rename(&p, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &p).unwrap();
        assert!(store.get(&h).is_err());
        assert!(verify_file(&p, &h).is_err());
        assert!(verify_file(&elsewhere, &h).is_ok());
    }

    #[test]
    fn the_size_cap_is_told_apart_from_damage() {
        let dir = tempfile::tempdir().unwrap();
        let big = vec![0u8; 1_000_000];
        let compressed = zstd::encode_all(&big[..], 3).unwrap();
        let e = decode_capped(&compressed[..], 100_000, |_| {}).unwrap_err();
        assert!(over_cap(&e).is_some());
        assert!(
            over_cap(&e.context("reading blob x")).is_some(),
            "context keeps it"
        );
        // a compressed file larger than any blob under the cap could be
        let padded = dir.path().join("padded");
        fs::write(&padded, vec![0u8; compressed_cap(4096) as usize + 1]).unwrap();
        assert!(over_cap(&open_blob_file(&padded, 4096).unwrap_err()).is_some());
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        let garbage = store.put(b"garbage").unwrap();
        fs::write(store.path_for(&garbage).unwrap(), b"not a zstd frame").unwrap();
        let e = store.get(&garbage).unwrap_err();
        assert!(over_cap(&e).is_none(), "damage is not the cap: {e:#}");
        let swapped = store.put(b"swapped").unwrap();
        fs::write(
            store.path_for(&swapped).unwrap(),
            zstd::encode_all(&b"tampered"[..], 3).unwrap(),
        )
        .unwrap();
        assert!(over_cap(&store.get(&swapped).unwrap_err()).is_none());
    }

    #[test]
    fn only_a_checked_copy_replaces_a_damaged_blob() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path().join("blobs")).unwrap();
        let h = store.put(b"original").unwrap();
        let p = store.path_for(&h).unwrap();
        fs::write(&p, b"not a zstd frame").unwrap();
        // a copy that does not match its name is refused and the damaged file stays
        let wrong = dir.path().join("wrong");
        fs::write(&wrong, zstd::encode_all(&b"tampered"[..], 3).unwrap()).unwrap();
        let e = format!("{:#}", store.replace_compressed(&h, &wrong).unwrap_err());
        assert!(
            e.contains(&format!("reading {}", wrong.display())),
            "the copy at fault is named: {e}"
        );
        assert_eq!(fs::read(&p).unwrap(), b"not a zstd frame");
        let good = dir.path().join("good");
        fs::write(&good, zstd::encode_all(&b"original"[..], 3).unwrap()).unwrap();
        store.replace_compressed(&h, &good).unwrap();
        assert_eq!(store.get(&h).unwrap(), b"original");
        let names = fs::read_dir(p.parent().unwrap()).unwrap().count();
        assert_eq!(names, 1, "no temporary file is left beside it");
    }
}
