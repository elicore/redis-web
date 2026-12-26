use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

const SUBMODULE_SOURCE_REL: &str =
    "../../subprojects/redispy-hiredis-compat/vendor/hiredis-py/vendor/hiredis";
const VENDORED_SOURCE_REL: &str = "vendor/hiredis";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSource {
    pub origin: &'static str,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    OverrideMissing {
        path: PathBuf,
    },
    NoSources {
        searched: Vec<(&'static str, PathBuf)>,
    },
    Ambiguous {
        matches: Vec<(&'static str, PathBuf)>,
    },
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::OverrideMissing { path } => write!(
                f,
                "REDIS_WEB_HIREDIS_SRC_DIR does not contain hiredis C sources: {}",
                path.display()
            ),
            ResolveError::NoSources { searched } => {
                writeln!(f, "unable to locate hiredis C sources; searched:")?;
                for (origin, path) in searched {
                    writeln!(f, "  - {}: {}", origin, path.display())?;
                }
                write!(
                    f,
                    "ensure the vendored hiredis tree exists or set REDIS_WEB_HIREDIS_SRC_DIR=/absolute/path/to/hiredis"
                )
            }
            ResolveError::Ambiguous { matches } => {
                writeln!(
                    f,
                    "multiple hiredis C source trees found; refusing to pick one implicitly:"
                )?;
                for (origin, path) in matches {
                    writeln!(f, "  - {}: {}", origin, path.display())?;
                }
                write!(
                    f,
                    "keep exactly one of the candidate trees or set REDIS_WEB_HIREDIS_SRC_DIR explicitly"
                )
            }
        }
    }
}

impl std::error::Error for ResolveError {}

pub fn candidate_source_dirs(manifest_dir: &Path) -> [(&'static str, PathBuf); 2] {
    [
        ("submodule", manifest_dir.join(SUBMODULE_SOURCE_REL)),
        ("vendored", manifest_dir.join(VENDORED_SOURCE_REL)),
    ]
}

pub fn existing_candidate_source_dirs(manifest_dir: &Path) -> Vec<PathBuf> {
    candidate_source_dirs(manifest_dir)
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| path.exists())
        .collect()
}

pub fn resolve_hiredis_source(
    manifest_dir: &Path,
    override_dir: Option<&Path>,
) -> Result<ResolvedSource, ResolveError> {
    if let Some(override_path) = override_dir {
        let path = normalize_path(override_path);
        if !is_hiredis_source_dir(&path) {
            return Err(ResolveError::OverrideMissing { path });
        }
        return Ok(ResolvedSource {
            origin: "REDIS_WEB_HIREDIS_SRC_DIR",
            path,
        });
    }

    let candidates = candidate_source_dirs(manifest_dir);
    let matches: Vec<(&'static str, PathBuf)> = candidates
        .iter()
        .filter(|(_, path)| is_hiredis_source_dir(path))
        .map(|(origin, path)| (*origin, normalize_path(path)))
        .collect();

    match matches.len() {
        0 => Err(ResolveError::NoSources {
            searched: candidates
                .iter()
                .map(|(origin, path)| (*origin, path.clone()))
                .collect(),
        }),
        1 => {
            let (origin, path) = matches.into_iter().next().expect("one match");
            Ok(ResolvedSource { origin, path })
        }
        _ => Err(ResolveError::Ambiguous { matches }),
    }
}

fn is_hiredis_source_dir(path: &Path) -> bool {
    path.join("hiredis.c").is_file()
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Deterministic content digest (FNV-1a 64-bit) over all files in a hiredis tree.
pub fn source_digest(dir: &Path) -> std::io::Result<String> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort();

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (relative, path) in files {
        let name = relative.to_string_lossy().replace('\\', "/");
        hash_bytes(&mut hash, name.as_bytes());
        hash_bytes(&mut hash, &[0]);
        let contents = fs::read(&path)?;
        hash_bytes(&mut hash, &(contents.len() as u64).to_le_bytes());
        hash_bytes(&mut hash, &contents);
    }
    Ok(format!("{hash:016x}"))
}

fn collect_files(
    root: &Path,
    dir: &Path,
    files: &mut Vec<(PathBuf, PathBuf)>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(root, &path, files)?;
        } else if file_type.is_file() {
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            files.push((relative, path));
        }
    }
    Ok(())
}

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}
