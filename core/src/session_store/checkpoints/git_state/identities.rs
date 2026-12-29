//! Preserve the serial stamp byte order even when metadata reads overlap.
use super::{error, file_identity, Path, Result};
use sha2::{Digest, Sha256};

const MAX_READERS: usize = 4;
const PARALLEL_THRESHOLD: usize = 256;

#[cfg(test)]
thread_local! {
    // Simulate slow metadata only for the final publication, on this caller.
    pub(in crate::session_store::checkpoints) static PROFILE: std::cell::Cell<Option<(usize, std::time::Duration)>> =
        const { std::cell::Cell::new(None) };
}

pub(super) fn digest_paths(
    root: &Path,
    prefix: &[u8],
    paths: &[String],
    publishing: bool,
) -> Result<String> {
    // Only the authority holder fans out. Unlocked preflight scans can
    // already run concurrently for different tasks.
    let readers = if !publishing || paths.len() < PARALLEL_THRESHOLD {
        1
    } else {
        MAX_READERS
    };
    #[cfg(test)]
    let (readers, delay) = if publishing { PROFILE.get() } else { None }
        .unwrap_or((readers, std::time::Duration::ZERO));
    let read = |chunk: &[String]| -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for path in chunk {
            bytes.extend_from_slice(path.as_bytes());
            bytes.push(0);
            #[cfg(test)]
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            file_identity(&root.join(path), &mut bytes)?;
        }
        Ok(bytes)
    };
    let mut hash = Sha256::new();
    hash.update(prefix);
    if readers == 1 || paths.is_empty() {
        hash.update(read(paths)?);
    } else {
        std::thread::scope(|scope| -> Result<()> {
            let (first, rest) = paths.split_at(paths.len().div_ceil(readers));
            // The caller handles one chunk. If a thread cannot be created,
            // read its entire slice locally rather than omitting any evidence.
            let jobs: Vec<_> = rest
                .chunks(first.len())
                .map(|chunk| {
                    let job = std::thread::Builder::new().spawn_scoped(scope, move || read(chunk));
                    (chunk, job)
                })
                .collect();
            hash.update(read(first)?);
            for (chunk, job) in jobs {
                let bytes = match job {
                    Ok(handle) => handle
                        .join()
                        .map_err(|_| error("Checkpoint metadata reader panicked"))??,
                    Err(_) => read(chunk)?,
                };
                hash.update(bytes);
            }
            Ok(())
        })?;
    }
    Ok(format!("{:x}", hash.finalize()))
}
